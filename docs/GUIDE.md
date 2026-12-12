# Spawned Guide

The user guide for the spawned actor framework: lifecycle, messaging, execution
modes, timers, type erasure, the registry, links, execution groups, supervision,
metrics and testing. For a quick introduction, see the [README](../README.md); for
upgrades, see [MIGRATION.md](MIGRATION.md); for runnable programs, see the
[examples index](../examples/README.md). The guarantees themselves, with the test
or model that checks each one, are collected in the
[semantics contract](design/semantics.md).

## Table of Contents

- [Actor Lifecycle](#actor-lifecycle)
- [Context](#context)
- [ActorRef](#actorref)
- [Execution Modes and Backends](#execution-modes-and-backends)
- [Timers](#timers)
- [send\_message\_on](#send_message_on)
- [spawn\_listener](#spawn_listener)
- [Type Erasure: Recipient and Receiver](#type-erasure-recipient-and-receiver)
- [Registry](#registry)
- [Response\<T\>](#responset)
- [Deferred replies and pipe-to-self](#deferred-replies-and-pipe-to-self) (v0.8)
- [Message Trait](#message-trait)
- [Error Handling](#error-handling)
- [spawned-rt](#spawned-rt)
- [Links, monitors and exit signals](#links-monitors-and-exit-signals) (v0.8)
- [Execution groups and supervision](#execution-groups-and-supervision) (v0.7)
- [Introspection](#introspection) (v0.9)
- [Metrics](#metrics)
- [Testing your actors](#testing-your-actors)
- [Experimental in 0.8](#experimental-in-08)
- [Further reading](#further-reading)

---

## Actor Lifecycle

Every actor goes through three phases:

1. **`started()`** — called once before the actor begins processing messages. Use this for initialization: starting timers, opening resources, etc. It may fail or opt out (`Result`, `Init`; see [Starting an actor](#starting-an-actor-v09)); a failed start never runs `stopped()`.
2. **Message loop** — the actor processes messages one at a time via `Handler<M>` implementations.
3. **`stopped()`** — called once after the message loop exits, unless the exit was a kill or an exit signal (see [When `stopped()` does not run](#when-stopped-does-not-run)). Use this for cleanup.

```rust
#[actor(protocol = MyProtocol)]
impl MyActor {
    #[started]
    async fn started(&mut self, ctx: &Context<Self>) {
        // Start a periodic timer
        send_interval(Duration::from_secs(10), ctx.clone(), Tick);
    }

    #[stopped]
    async fn stopped(&mut self, _ctx: &Context<Self>) {
        tracing::info!("actor shutting down");
    }

    #[send_handler]
    async fn handle_tick(&mut self, _msg: Tick, _ctx: &Context<Self>) {
        // periodic work
    }
}
```

Generated async handlers with no await or opaque macro, and messages without
destructors, can finish directly
inside guarded mailbox dispatch, avoiding a per-message future allocation.
Messages with destructors, methods that suspend, deferred handlers, nested items
(including statics), closures, async blocks, and opaque macro/attribute bodies keep
the async adapter. This is automatic: inherent async methods and direct
`Handler::handle` futures remain lazy, and dispatch retains panic containment,
reply accounting and actor tracing context. Every macro is treated as opaque,
including `assert!`, `format!`, `vec!` and tracing macros; handlers using them
keep the async adapter.

### Panic Recovery

All three phases are wrapped in `catch_unwind`:

- **Panic in `started()`** — the actor stops immediately. No messages are processed, `stopped()` is not called.
- **Panic in a handler** — the current message is lost. The actor stops and `stopped()` is called.
- **Panic in `stopped()`** — the panic is logged and `join()` still returns, but the exit reason becomes `Panic("panic in stopped(): ...")` unless the actor was killed (a kill's `Killed` stands).

In all cases, `join()` will eventually return and subsequent `send()`/`request()` calls return `Err(NoProc)`.

### Compile-time lints

`#[actor]` emits two warnings at compile time. They generate no runtime code;
`-D warnings` turns them into errors.

- **Shared mutable state.** The macro warns at every `Arc<Mutex<_>>`,
  `Arc<RwLock<_>>`, `Arc<Atomic*>` or `Rc<RefCell<_>>` it finds in the
  `#[actor]` impl block, as a type (`fn new(db: Arc<Mutex<Db>>) -> Self`, a
  `let` type) or as a constructor (`Arc::new(Mutex::new(..))`,
  `Rc::new(RefCell::new(..))`). Bare and qualified paths match, including
  `tokio::sync` and `parking_lot` locks. An actor should own its state:
  sharing it breaks the isolation supervision relies on (a restarted actor
  inherits whatever the old one left behind the lock), and a panic while
  holding a std lock poisons it for every holder. Send messages to the owning
  actor instead; published snapshots (ROADMAP rank 10) will cover the
  many-readers case. For deliberate sharing, write
  `#[actor(allow_shared_state)]`.

  The check is syntactic and sees only the impl block: `#[actor]` is placed on
  the impl, not the struct, so a field whose shared value is built outside that
  block (a struct literal in `main`, a constructor in another `impl`), or hidden
  behind a type alias, is not flagged. `Arc` of immutable data (`Arc<str>`,
  `Arc<Config>`) and locks the actor owns outright (`Mutex<T>` without `Arc`)
  are not flagged.
- **`panic = "abort"`.** When the crate is built with `panic = "abort"`, the
  first `#[actor]` in the crate warns: a panicking handler then aborts the
  whole process instead of stopping one actor, so supervisors, links, monitors
  and `stopped()` never see the failure (semantics P2). Detection uses
  `cfg(panic = "abort")`, so it follows the profile that builds the crate.
  For a deliberate abort build, write `#[actor(allow_panic_abort)]` on each
  actor in the crate.

The flags combine with protocols: `#[actor(protocol = P, allow_shared_state)]`.

### Stopping an Actor

Call `ctx.stop()` from inside a handler or lifecycle hook. This cancels the actor's internal token, causing the message loop to exit after the current handler finishes.

From outside, use the actor's `ChildHandle` (`actor_ref.child_handle()`): `stop()` exits `Normal` and `stop_with_reason(reason)` picks the reason (`stop_with_reason(ExitReason::Shutdown(None))` for a shutdown). All are cooperative: the running handler finishes and `stopped()` runs. They ignore `trap_exit`. `ActorRef` itself has no stop method; an explicit shutdown message in your protocol also works.

### Clean exits with a payload (v0.9)

A clean stop can say why, as OTP's `{shutdown, Term}`:

```rust
ctx.stop_with_reason(ExitReason::shutdown_with("peer disconnected: TooManyPeers"));
```

`ExitReason::Shutdown(Option<Arc<str>>)` holds the optional explanation:
`Shutdown(None)` is the bare `shutdown`, `Shutdown(Some(why))` (built with
`ExitReason::shutdown_with(why)`) the payload form. The payload only explains
the stop; every policy treats both forms exactly alike:

- a Transient or Temporary child is not restarted (`is_abnormal()` is false);
- it is not logged or counted as a crash (the `actors_exited_shutdown_total`
  metric counts it);
- as an exit signal or link notice it ends a non-trapping actor with the same
  full reason, without `stopped()`, and a trapping actor receives it in
  `Exit`;
- `Down`, `Exit`, `join()`/`wait_exit`, `ActorError::ActorStopped` and the
  supervisor's `ChildSnapshot::last_exit` carry the full reason.

Match the class with `ExitReason::Shutdown(_)` or `reason.is_shutdown()`, and
read the payload with `reason.shutdown_payload()`. A pattern
`ExitReason::Shutdown(None)` matches only the bare form. Cloning the reason
into many `Down` and `Exit` messages copies a reference count, and
`ExitReason` stays 24 bytes. The payload is text, like `Panic(String)`; encode
structured causes into it, or send them to the observer as a message before
stopping.

Stopping discards messages still queued: once the stop is observed no further message is handled, and queued requests fail with `ActorStopped(reason)`, the actor's final exit reason.

### When `stopped()` does not run

As in OTP (`terminate/2` runs only for exits the process takes itself), `stopped()` runs for `ctx.stop()`, an administrative stop (`ChildHandle::stop`/`shutdown`/`stop_with_reason`), a panic in a handler, and a parent's exit to a **trapping** actor. It is **skipped** when the exit is begun by:

- a kill (`ChildHandle::kill()`, `exit(Kill)`, a supervisor's kill escalation at `shutdown_timeout`), unless `stopped()` already began;
- an untrapped exit signal or link notice (`ChildHandle::exit(reason)`, a linked peer's abnormal exit);
- a supervisor's or system's shutdown, or a `start_link` parent's exit, to an actor that does **not** trap exits: the parent's exit is an exit signal (design E3);
- the runtime dropping the actor (`Killed`).

Every skip is logged at `debug` with `event = "stopped_skipped"`, the actor id and type, `cause` (`kill`, `exit_signal` or `runtime_drop`) and `reason`. The log is emitted whether or not the actor overrides `stopped()`. For an actor that does (`#[actor]` with a `#[stopped]` hook, or a hand-written impl that sets `const HAS_STOPPED: bool = true`), the first skip per actor type is a `warn` naming the remedy below; later skips of that type stay at `debug`. The lifecycle trace (feature `lifecycle-trace`) records the same decision as `Hook` `skip`.

If cleanup must run on a supervisor's shutdown, trap exits first thing in `started()`; the parent's exit then ends the actor through `stopped()`, after the messages queued before it:

```rust
async fn started(&mut self, ctx: &Context<Self>) {
    ctx.trap_exit(true); // shutdown runs stopped(); linked peers' deaths arrive as `Exit`
}
```

A trapping actor still handles the messages queued before the parent's exit. To refuse late work, check `ctx.exit_pending()`: it is `true` once the actor's exit has begun (`ctx.stop()`, an administrative stop, a kill, an untrapped signal, a panic; also in `stopped()`) or a parent exit is queued behind the current message. A trapped `Exit` from a linked peer or a non-parent `exit` is not a pending exit. It is advisory: a signal can arrive right after it returns `false`.

```rust
#[request_handler]
async fn handle_work(&mut self, msg: Work, ctx: &Context<Self>) -> Result<(), Refused> {
    if ctx.exit_pending() {
        return Err(Refused::ShuttingDown);
    }
    // ...
}
```

A long-running handler (or a helper or piped job) that should wind down when the actor is asked to stop can await `ctx.stopping()` (tasks mode). It resolves once `exit_pending()` is `true`, for the same events, and is ready at once if it already is (including in `stopped()`). The future is `Send + 'static`, so it can go into `tokio::select!`, `ctx.pipe` or `ctx.spawn_helper`. It does not preempt anything: the handler chooses what to do, and the actor exits after the handler returns. A kill wakes it too, but a killed actor still waits for the handler to return. An actor that never calls it pays nothing.

```rust
#[request_handler]
async fn handle_fetch(&mut self, msg: Fetch, ctx: &Context<Self>) -> Result<Page, Refused> {
    tokio::select! {
        page = self.fetch(msg) => Ok(page),
        () = ctx.stopping() => Err(Refused::ShuttingDown),
    }
}
```

Threads mode has no `stopping()`: a blocking handler cannot wait for its work and a stop at the same time, so it checks `ctx.exit_pending()` between chunks of work.

State that must be released on every exit, including kills and runtime drops, belongs in `Drop`.

---

## Context

`Context<A>` is the handle passed to every handler and lifecycle hook. It provides access to the actor's own mailbox and lifecycle controls.

| Method | Description |
|--------|-------------|
| `ctx.stop()` | Signal the actor to stop after the current handler finishes |
| `ctx.send(msg)` | Send a fire-and-forget message to this actor (self-send) |
| `ctx.request(msg)` | Send a request and wait for the reply (tasks: async, threads: blocking) |
| `ctx.request_with_timeout(msg, duration)` | Send a request with a custom timeout |
| `ctx.send_request(msg, deadline)` | Send a request without waiting (`gen_server:send_request/2` with an explicit deadline) and get its `ReplyReceiver<R>` (tasks: a future, threads: `recv()`/`try_recv()`) yielding `Result<R, ActorError>`; the deadline (a `Duration`, an `Instant` or `Deadline::Never`) is fixed at send |
| `ctx.recipient::<M>()` | Get a type-erased `Recipient<M>` for this actor |
| `ctx.actor_ref()` | Get an `ActorRef<A>` from the context |
| `ctx.id()` | This actor's `ActorId` |
| `ctx.monitor(&child_handle)` | Receive a `Down` message when the target exits; returns a `MonitorRef` |
| `ctx.demonitor(monitor_ref)` | Cancel a monitor (a fence with OTP's `flush`: no `Down` afterwards, not even one already queued) |
| `ctx.link(&child_handle)` / `ctx.unlink(&child_handle)` | Bidirectional exit propagation (see [Links, monitors and exit signals](#links-monitors-and-exit-signals)) |
| `ctx.try_link(&child_handle)` | Link, or `Err(NoProc)` if the target is already gone |
| `ctx.exit(&child_handle, reason)` | Send an exit signal from this actor (OTP `exit/2`) |
| `ctx.trap_exit(bool)` | Receive exit signals and link notices as `Exit` messages instead of exiting |
| `ctx.exit_pending()` | Whether this actor's exit has begun or a parent exit is queued |
| `ctx.stopping()` | Future resolved once `exit_pending()` is `true` (tasks mode; `Send + 'static`, for `select!`) |
| `ctx.spawn_helper(future)` / `ctx.spawn_blocking_helper(f)` | Actor-owned helper tasks, cancelled and joined before cleanup completes (v0.7) |
| `ctx.register_name(name)` | Register this actor under a name, released with its generation (v0.7) |
| `ctx.execution_group()` | The `ExecutionGroup` a managed actor runs on (v0.7) |
| `ctx.mailbox_depth()` | Queued messages (with the `metrics` feature) |

`actor_ref.context()` returns the actor's `Context`, useful for setting up timers or stream listeners from outside the actor.

### Self-scheduling example

```rust
#[send_handler]
async fn handle_tick(&mut self, _msg: Tick, ctx: &Context<Self>) {
    self.do_work();
    // Schedule the next tick
    send_after(Duration::from_secs(5), ctx.clone(), Tick);
}
```

---

## ActorRef

`ActorRef<A>` is the external handle to a running actor. Cloneable, `Send + Sync`.

| Method | Description |
|--------|-------------|
| `actor_ref.send(msg)` | Fire-and-forget. Returns `Result<(), ActorError>` |
| `actor_ref.request(msg)` | Request with default 5s timeout. Tasks: `.await`, Threads: blocking |
| `actor_ref.request_with_timeout(msg, duration)` | Request with custom timeout |
| `actor_ref.with_request_timeout(duration)` | Clone a configured handle for generated protocol methods (v0.7) |
| `actor_ref.send_request(msg, deadline)` | Returns the request's `ReplyReceiver<R>` (as `ctx.send_request`) |
| `actor_ref.recipient::<M>()` | Get a type-erased `Recipient<M>` |
| `actor_ref.context()` | Get a `Context<A>` (for timer setup, etc.) |
| `actor_ref.join()` | Wait until the actor has fully stopped (tasks: `.await`, threads: blocking) |
| `actor_ref.id()` | The actor's `ActorId` |
| `actor_ref.child_handle()` | Type-erased `ChildHandle` for monitors, links and exit observation |
| `actor_ref.exit_reason()` / `actor_ref.wait_exit()` | The `ExitReason` once stopped |
| `actor_ref.ready()` | The instance's committed startup result: `Ok(())` once ready, or the start's error (`StartError::Ignored` for `Init::ignore()`; every placement, v0.9) |
| `actor_ref.mailbox_depth()` | Queued messages (with the `metrics` feature) |

### Starting an actor (v0.9)

The verbs are OTP's ([design](design/unified-start.md)):

| Verb | Waits for `started()` | Link/monitor | Placement | OTP |
|---|---|---|---|---|
| `a.spawn()` | no (`ready()` reports later) | no | unmanaged `Backend::Async` | `proc_lib:spawn` |
| `a.start().await` | yes | no | unmanaged `Backend::Async` | `gen_server:start` |
| `a.start_link(&ctx).await` | yes | linked to `ctx`'s actor before `started()` | the parent's | `gen_server:start_link` |
| `a.start_monitor(&ctx).await` | yes | monitored by `ctx`'s actor | the parent's | `gen_server:start_monitor` |
| `a.with_options(opts).<verb>` | as the verb | as the verb | `opts` (`group`, `backend`, `placement_of`), else as the verb | `spawn_opt`, `{local, Name}`, `{timeout, T}` |

```rust
use spawned_concurrency::tasks::{ActorStart as _, Backend, StartOptions};
use spawned_concurrency::{StartError, StartOutcome};

let actor = MyActor::new().spawn();                              // no wait
let actor = MyActor::new().start().await?;                       // waits for started()
let actor = MyActor::new().with_options(Backend::Thread).spawn()?;
let actor = MyActor::new().with_options(&group).spawn()?;        // an ExecutionGroup
let actor = MyActor::new()
    .with_options(StartOptions::new().name("rpc").init_timeout(Duration::from_secs(5)))
    .start()
    .await?;
```

A waiting start answers `Ok(actor)` when `started()` returned ready (`Ok((actor,
monitor_ref))` for `start_monitor`), or a `StartError`. `Init::ignore()`
answers `Err(StartError::Ignored { .. })`: OTP's `ignore`, not a failure
(`StartError::is_ignored`), carried in the error so that the common case reads
`a.start().await?`. A caller that treats `ignore` as a success converts any
verb's result, or `ready()`'s, with `StartOutcome::from_result`:

```rust
match StartOutcome::from_result(Worker::new().start_link(&ctx).await)? {
    StartOutcome::Started(worker) => self.worker = Some(worker),
    StartOutcome::Ignored { .. } => {} // disabled by configuration
}
```

Stage 1 runs in the call (before any `.await`), so a dropped
`Starting` still started the actor; dropping it only abandons the wait.
`Starting::actor_ref()` gives the not-yet-ready instance.

**Results** (`StartError`). Stage 1 refusals create nothing: `Closed`,
`Capacity`, `AlreadyStarted { name, existing }`, `ParentExited`,
`InvalidOptions`, `System`. After the child existed: `InitFailed { cause }`
(`Err(e)` or `Init::error(e)`, the child ended `Normal`), `InitExited {
reason }` (a kill, an untrapped exit signal, a panic, `ctx.stop*` or
`Init::stop` during `started()`; `reason` is the final one),
`InitTimeout`, and `Ignored` (not a failure: the child ended `Normal`). An
error is answered only after the child's publication: its
state is dropped, its notices are sent and its name is free, so a retry never
overlaps it. If its destructor hangs past the cleanup deadline (5 s
unmanaged), the answer carries `pending: Some(handle)`.

**Fallible `started()`.** It may return `()`, `Result<(), E: Display>`,
`Result<Init<Self>, E>` or `Init<Self>`:

```rust
#[started]
async fn started(&mut self, ctx: &Context<Self>) -> Result<Init<Self>, std::io::Error> {
    let socket = bind(self.port).await?;            // Err(e): InitFailed
    if self.disabled { return Ok(Init::ignore()); } // Err(StartError::Ignored)
    self.socket = Some(socket);
    Ok(Init::continue_with(Handshake))              // ready; Handshake runs first
}
```

No failed start runs `stopped()` (OTP skips `terminate/2` when `init/1`
fails): release what `started()` acquired before returning an error, or hold
it in RAII guards. `ctx.stop()` inside `started()` is the same as returning
`Init::stop(Normal)`. An administrative stop (`ChildHandle::stop`) that
arrives while `started()` runs waits for it, as OTP's `gen_server:stop`: the
start succeeds, then the actor stops through `stopped()`. `Init::continue_with(msg)` (OTP `handle_continue`) handles
`msg` before any mailbox entry, including messages sent while `started()`
ran; readiness is committed before it, so it is not a barrier against
termination.

**Links and monitors at start.** `start_link`/`start_monitor` commit the edge
atomically with the start, before `started()`; a parent whose exit began is
refused (`ParentExited`). A parent killed (or hit by an untrapped exit
signal) while it waits for the child's `started()` stops waiting at once:
the start answers `ParentExited` and the parent's turn ends, as in OTP the
caller dies without waiting for `init/1`; the child gets the parent's exit
through its link. A failed start's `Exit` (trapping parent) or `Down`
is consumed by the error; a non-trapping parent still exits on a
non-`Normal` failure, as the link kills the caller in OTP. An init timeout
never reaches a waiting parent. The waiting parent's turn is blocked: a
request from the child's `started()` back to its parent waits for its
timeout (as `gen_server:call` from `init/1`).

**Placement.** `start_link` and `start_monitor` place the child in the
parent's placement (its group and shard, or its backend; no fallback: a
closed or full group fails the start). `spawn` and `start` never inherit;
`StartOptions::placement_of(&ctx)` opts in.

**Names.** `StartOptions::name` takes a typed `Name<A>` (`Name::new("x")` is
`const`): committed with the start (a clash is `AlreadyStarted` with the
holder's handle), found with `Name::whereis()`, released at publication
before any notice or answer.

threads mode has the same verbs; the waiting ones block and return
`Result<T, StartError>`, and `StartOptions` has no placement.

---

## Execution Modes and Backends

Spawned has two execution modes with the same `Actor`, `Handler<M>`,
`ActorRef<A>` and `Context<A>` types. Switching requires changing imports and
adding/removing `async`/`.await` on handlers and lifecycle hooks.

- **`tasks`** (`spawned_concurrency::tasks`): async/await on Tokio. Use it for
  async I/O, many dynamic actors (thousands) and integration with async libraries.
- **`threads`** (`spawned_concurrency::threads`): synchronous handlers, one native
  OS thread per actor. Use it for simplicity or CPU-bound actors with a moderate
  actor count. It needs no active Tokio executor but still compiles Tokio through
  `spawned-rt`.

In `tasks` mode, the `Backend` enum controls where an actor's message loop runs.
Existing actor/protocol definitions work with every value. `Backend::Async` is the
supported default; choose another backend for a specific isolation or blocking
requirement, then measure the application.

| Mode | Appropriate work | Resource model |
|---|---|---|
| `Backend::Async` (default) | Async I/O, many dynamic actors, general request/reply | Actors share Tokio workers; a running handler must cooperate and must not block |
| `Backend::Blocking` | Persistent actors that perform blocking calls (file system, synchronous HTTP) | Each actor occupies a Tokio blocking-pool worker until it stops; excess actors queue, including startup |
| `Backend::Thread` | Actors needing a dedicated execution thread (CPU-bound or isolated work) | One dedicated root thread plus an isolated Tokio runtime with one async helper worker per actor; blocking helpers can add threads |
| `threads` module | Synchronous actor handlers | One native OS thread per actor; synchronous API |

```rust
use spawned_concurrency::tasks::{ActorStart as _, Backend};

let a = MyActor::new().spawn();                                   // async on Tokio
let b = MyActor::new().with_options(Backend::Blocking).spawn()?;  // blocking I/O
let c = MyActor::new().with_options(Backend::Thread).spawn()?;    // dedicated thread
```

`Backend::Async` emits a tracing warning (debug builds only) if a poll takes
longer than 10 ms; use `Backend::Blocking` or `Backend::Thread` for slow work.

Stop and await actors when their work is finished. A dedicated thread does not
make one long-running handler preemptible, and a persistent blocking actor does
not release its worker between messages. Size persistent populations accordingly.
Archived backend benchmarks found these limits:

- **`Backend::Blocking` stalls past the blocking pool.** Tokio's blocking pool
  defaults to 512 threads. With 1,024 persistent blocking actors every run hit
  the benchmark watchdog; with 512 every run completed (macOS and Linux). Raise
  `max_blocking_threads` on your runtime or keep the population below it.
- **Per-actor runtimes cost file descriptors.** Each isolated runtime owns a
  reactor. A per-actor current-thread runtime variant failed to start 1,024
  actors under a 4,096-descriptor soft limit and completed once the limit was
  raised to 16,384. `Backend::Thread` also creates one runtime per actor, so
  check `ulimit -n` before running about a thousand of them.
- **Spinning shards burn their cores when idle.** The private spinning pinned
  profile measured about one busy core per worker with no traffic (eight
  busy-core equivalents on eight workers). The public pinned groups park instead.

Sources: [design findings](https://github.com/lambdaclass/spawned/blob/efba24340a01df82f872ec422b9dbaf48f897b04/legacy/benchmarks/DESIGN-FINDINGS.md) and the
[backend study findings](https://github.com/lambdaclass/spawned/blob/efba24340a01df82f872ec422b9dbaf48f897b04/legacy/research/backend-experiments/2026-11-06-fede/FINDINGS.md);
throughput conclusions are in the [benchmarks README](../benchmarks/README.md#conclusions).

`Backend::Thread` drives lifecycle hooks and handlers on its dedicated root
thread. Its isolated multithread Tokio runtime has one async worker, configured
independently of `TOKIO_WORKER_THREADS`. Async helpers, timers and nested
`Backend::Async` actors progress on that worker while the root thread blocks;
`block_in_place` remains supported. One blocked async worker can still stall
other work assigned to it, so await blocking helpers instead of assuming
unlimited parallel progress. Tokio can create additional threads for
`spawn_blocking`, filesystem or DNS work, and each isolated runtime consumes
reactor descriptors. Stop and join nested actors before their owning runtime
exits: actor `join()` waits for the actor, not for detached helpers or runtime
destruction. `spawned_rt::threads::block_on` uses the same one-worker runtime.

The runtime is deliberately not `current_thread`: there, async helpers only
progress while the root thread polls them, so a handler that synchronously waits
for a local async helper would deadlock, and `block_in_place` would panic. See
the [dedicated-runtime review](https://github.com/lambdaclass/spawned/blob/efba24340a01df82f872ec422b9dbaf48f897b04/legacy/docs/reviews/dedicated-runtime.md).

### Actors on different runtimes

Actors hosted on separate Tokio runtimes exchange ordinary messages and
request/reply through `ActorRef`. Sending an `ActorRef` does not migrate an actor
or its Tokio I/O resources. Separate runtimes add threads and inter-runtime
wakeups, and their capacity cannot rebalance automatically; communication
compatibility alone is not a reason to create more runtimes. For owned,
budgeted runtimes use [execution groups](#execution-groups-and-supervision).

Public owned parked pinned shards and bounded native pools are described under
[execution groups](#execution-groups-and-supervision). The private research
selectors (pinned and spinning shards, alternative schedulers) are not part of
the published crates (they were removed after the study, last at `bf59ace0`;
see [benchmarks](../benchmarks/README.md#removed-experiments)), and Tokio
stays the default. Their measurements and reproduction guides are
archived in [the backend notes](https://github.com/lambdaclass/spawned/blob/efba24340a01df82f872ec422b9dbaf48f897b04/legacy/docs/BACKENDS.md) and the
[backend research index](https://github.com/lambdaclass/spawned/blob/efba24340a01df82f872ec422b9dbaf48f897b04/legacy/research/backend-experiments/README.md).

---

<a id="tokio-free-synchronous-builds-unreleased"></a>

### Tokio-free synchronous builds (v0.7)

Disable the default `async` feature on both Spawned crates to use only the
synchronous `threads::Actor` API without compiling Tokio. Native actors still
use one OS thread per actor and native helper threads; this is a dependency
boundary, not a shared worker pool. ActorSystem and supervision require async.
Cargo feature unification can re-enable Tokio if another dependency enables async.

The [isolated example](../examples/thread_only/README.md) exercises protocols,
requests, links, monitors, timers, completion and optional metrics. Its independent
workspace and graph check avoid accidental activation by other workspace examples:

```sh
cargo run --locked --manifest-path examples/thread_only/Cargo.toml --features metrics,async
python3 scripts/check-thread-only.py
```

The fixture's own `async` feature is deliberately unrelated to the dependency's,
so this also checks feature-aware protocol generation.

## Timers

Timers send messages to actors after a delay or at regular intervals.

### `send_after`

Sends a single message after a delay.

```rust
use spawned_concurrency::tasks::{send_after, Context};

// Inside a handler or started()
let timer = send_after(Duration::from_secs(5), ctx.clone(), MyMessage);

// Cancel before it fires
timer.cancellation_token.cancel();
```

### `send_interval`

Sends a message repeatedly at a fixed interval. The message type must implement `Clone`.

```rust
use spawned_concurrency::tasks::send_interval;

let timer = send_interval(Duration::from_secs(1), ctx.clone(), Tick);

// Stop the interval
timer.cancellation_token.cancel();
```

### `TimerHandle`

Both functions return a `TimerHandle` with two public fields:

- `join_handle` — the spawned task/thread handle
- `cancellation_token` — cancel the timer before it fires (or stop an interval)

Timers are automatically cancelled when the actor stops.

---

## send_message_on

Sends a message to an actor when an external event completes.

**Tasks mode** — takes a `Future`:

```rust
use spawned_concurrency::tasks::send_message_on;

// Send Shutdown to the actor when ctrl_c resolves
send_message_on(ctx, rt::ctrl_c(), Shutdown);

// Send DataReady after an async operation completes
send_message_on(ctx, fetch_data(), DataReady);
```

**Threads mode** — takes a `FnOnce()` closure:

```rust
use spawned_concurrency::threads::send_message_on;

// Send Shutdown when the closure returns (blocking call)
send_message_on(ctx, rt::ctrl_c(), Shutdown);
```

If the actor stops before the event completes, the message is not sent.

---

## spawn_listener

Forwards items from a stream (tasks) or iterator (threads) to an actor as messages.

**Tasks mode** — takes an async `Stream`:

```rust
use spawned_concurrency::tasks::spawn_listener;

let stream = ReceiverStream::new(rx);
let handle = spawn_listener(ctx, stream);
```

**Threads mode** — takes an `IntoIterator`:

```rust
use spawned_concurrency::threads::spawn_listener;

let items = vec![Push { value: 1 }, Push { value: 2 }];
let handle = spawn_listener(ctx, items);
```

The listener stops when:
- The stream/iterator is exhausted
- The actor stops (cancellation token is triggered)
- Sending to the actor's mailbox fails

---

## Type Erasure: Recipient and Receiver

When you need to send a specific message type to an actor without knowing its concrete type, use `Recipient<M>`.

```rust
pub type Recipient<M> = Arc<dyn Receiver<M>>;
```

`Receiver<M>` is the object-safe trait that provides `send()` and `send_request()` for a single message type (on a `Recipient`, `send_request` takes a `Deadline`: `Deadline::after(d)` or `d.into()`). It is sealed: `ActorRef` and `Context` implement it, and test doubles come from `spawned_test`.

### Getting a Recipient

```rust
let recipient: Recipient<Notify> = actor_ref.recipient();
// or from inside a handler:
let recipient: Recipient<Notify> = ctx.recipient();
```

### Using a Recipient

```rust
// Fire-and-forget
recipient.send(Notify { text: "hello".into() })?;

// Request with timeout (tasks mode)
let result = request(&*recipient, GetCount, Duration::from_secs(5)).await?;

// Request with timeout (threads mode)
let result = request(&*recipient, GetCount, Duration::from_secs(5))?;
```

### When to use

- Passing actor references to other actors without exposing the concrete type
- Storing heterogeneous actor references in collections
- Cross-module boundaries where you want to depend on a message type, not an actor type

Note: For most cases, protocol-generated `XRef` types (e.g., `NameServerRef = Arc<dyn NameServerProtocol>`) are a better fit since they expose the full protocol interface. `Recipient<M>` is the escape hatch for single-message type erasure.

---

## Registry

Global name-based registry for discovering actors at runtime. Stores any `Clone + Send + Sync + 'static` value.

```rust
use spawned_concurrency::registry;
```

| Function | Description |
|----------|-------------|
| `registry::register(name, value)` | Register a value by name. Returns `Err(AlreadyRegistered)` if the name is taken. |
| `registry::whereis::<T>(name)` | Look up a value by name. Returns `None` if not found or wrong type. |
| `registry::unregister(name)` | Remove a registration. |
| `registry::registered()` | List all registered names. |

### Example

```rust
// Register a protocol reference
let ns_ref = ns.to_name_server_ref();
registry::register("name_server", ns_ref)?;

// Look it up elsewhere
let ns: Option<NameServerRef> = registry::whereis("name_server");
if let Some(ns) = ns {
    let result = ns.find("Joe".into()).await.unwrap();
}
```

The registry uses `Any`-based downcasting, so `whereis` returns `None` if the stored type doesn't match the requested type.

---

## Response\<T\>

`Response<T>` is the return type for protocol request methods. It works in both execution modes:

- **Tasks mode** — wraps the request's `ReplyReceiver`. Use `.await` to get `Result<T, ActorError>`.
- **Threads mode** — wraps a pre-computed result. Use `.unwrap()`, `.expect()` or `.into_result()` directly.

### Methods (sync)

| Method | Description |
|--------|-------------|
| `.into_result()` | The `Result<T, ActorError>` |
| `.unwrap()` | Extract the value, panic on error |
| `.expect(msg)` | Extract the value, panic with custom message on error |
| `.is_ok()` | Returns `true` if the response is ready and `Ok` |
| `.is_err()` | Returns `true` if the response is ready and `Err` |
| `.map(f)` | Transform the inner value if `Ok` |

A tasks-mode response that was not awaited is *pending*. Off an async
runtime (plain synchronous code), `into_result`, `unwrap`, `expect` and `map`
block until the reply, its deadline or the actor's death. Inside a runtime
they panic, since blocking an executor thread can deadlock the actor that
must answer: `.await` it. `is_ok` and `is_err` borrow and cannot wait, so on
a pending response they panic instead of answering `false` (0.7 answered
`false`, and `unwrap` always panicked).

### Async usage (tasks mode)

```rust
// .await returns Result<T, ActorError>
let result = ns.find("Joe".into()).await.unwrap();
```

### Sync usage (threads mode)

```rust
// .unwrap() extracts the value directly
let result = ns.find("Joe".into()).unwrap();
```

`Response::ready(result)` creates a pre-computed response — this is what the `#[protocol]` macro generates for threads-mode blanket impls.

---

<a id="protocol-timeout-configuration-unreleased"></a>

### Protocol timeout configuration (v0.7)

Generated requests retain the five-second default. Set a default for one
protocol and override selected request methods:

```rust
#[protocol(timeout = std::time::Duration::from_secs(30))]
trait ImportProtocol: Send + Sync {
    fn import(&self, block: Vec<u8>) -> Response<()>;
    #[request_timeout(std::time::Duration::from_secs(2))]
    fn status(&self) -> Response<u64>;
}
```

Use `actor.with_request_timeout(limit).status()` for a call-specific override.
It returns a cloned configured handle, so retaining it applies that setting to
its subsequent protocol calls. The original handle is unchanged. Priority is
handle setting, method attribute, protocol default, five seconds.

Configure before converting to a protocol reference:
`actor.with_request_timeout(limit).to_import_ref()`. The configured handle also
implements the protocol, including cfg-gated methods and its `ToXRef` converter.
Existing manually implemented protocol fakes need no new methods. An already
erased `ImportRef` does not expose the concrete-handle builder.

Settings are `std::time::Duration` expressions; method expressions are evaluated
before message arguments move. Send-only methods have no timeout, and a
`request_timeout` attribute on one is a compile error. Manual message calls use
`request_with_timeout(msg, limit)`.

Enqueue still happens when the generated method is called. The deadline is
fixed then, at send (send time plus the timeout, as OTP's `call`), and travels
with the request; in async mode the response future waits until that deadline
when polled. In native mode the protocol call blocks immediately. Timeout/drop does not cancel accepted work or
roll back side effects; decide retry safety in application code. These settings
do not propagate deadlines to downstream requests.

Run the [asserted example](../examples/capabilities/src/bin/protocol_timeouts.rs)
in both modes, or follow the [0.7 client migration guide](MIGRATION.md#preparing-for-07).

## Deferred replies and pipe-to-self

A handler that would await downstream work blocks its whole mailbox. Instead,
take the request's reply obligation out of the turn and answer it later; the
caller and the protocol do not change.

Every `Handler::handle` receives a `PendingReply<'_, R>`. `#[request_handler]`
methods answer it for you with their return value. A `#[deferred_handler]`
receives it:

```rust
#[actor(protocol = PeerTableProtocol)]
impl PeerTable {
    #[deferred_handler]
    async fn wait_for_peer(&mut self, msg: WaitForPeer, reply: PendingReply<'_, Lease>,
                           _ctx: &Context<Self>) {
        if let Some(lease) = self.take_lease(&msg.caps) {
            reply.reply(lease);
            return;
        }
        match reply.defer() {
            Ok(token) => self.waiters.push_back((msg.caps, token)), // a ReplyTo<Lease>
            Err(DeferError::Overloaded) => {} // the caller was already answered Overloaded
            Err(DeferError::Closed) => {}     // the caller timed out or left
            Err(DeferError::NoCaller) => {}   // reached by `send`
            Err(_) => {}                      // `DeferError` is #[non_exhaustive]
        }
    }
}
```

Rules (the [design](design/deferred-replies.md) has the full contract):

- `defer()` takes one of the instance's `Actor::MAX_OUTSTANDING` credits
  (default 1024). At the bound the caller gets `Err(Overloaded)` at once.
- A `ReplyTo<R>` is `Send + 'static` and answers exactly once:
  `token.reply(v)` returns a `Delivery` (`Delivered`, `CallerGone`, `Expired`,
  `OwnerExited`); `token.overloaded()` answers `Err(Overloaded)`. As in OTP,
  the caller's timeout is the only deadline authority: a reply reads no
  clock, so `Expired` means the caller's expiry already ran (it sees
  `RequestTimeout`); a reply just after the deadline, before that expiry,
  is still `Delivered` and the caller gets the value.
- Dropping an unanswered token answers `ReplyDropped`. If the turn panicked or
  the actor is exiting, it is held instead and answered at the actor's death
  with its final reason. `stopped()` may still answer stored tokens; at the
  actor's death every open token answers `ActorStopped(reason)`.
- The deadline is the caller's, fixed at send. `token.is_closed()` tells you
  the caller can no longer be answered; the actor's deadline heap expires
  stored tokens when expiry is serviced and returns their credits.
- `PendingReplies<K, R>` is a bounded table of tokens by key (purges terminal
  entries on insert; `InsertError::{Duplicate, Full}` hands the token back; `into_parts()`
  gives the `InsertErrorKind` and the token together, so even a reason
  added later can be answered).

**Deadline-service progress.** Managed and unmanaged actors share a service
thread for token/job deadlines and scheduled job emits. It only decides
expiry and returns credits; the wakers and payload destructors an expiry
releases (a caller's waker, a discarded emit, a displaced job result, a
`done` closure's captures) run on separate disposal workers, so a blocking
destructor or waker in one actor does not delay another actor's deadlines.
They still occupy a worker (at most 64), so keep them short. Ordinary
`request()`/`request_with_timeout()`/`Response` timers and the
`send_after`/`send_interval` drivers are separate. Deadlines are not a hard
real-time guarantee.

**Answering with a reason.** The framework's errors (`ReplyDropped`,
`ActorStopped`, `Overloaded`, `RequestTimeout`) say what happened to the
request, not why your actor could not serve it. To carry your own reason, make
the reply type a `Result`, as `gen_server` replies `{error, Reason}`:

```rust
impl Message for GetPeer { type Result = Result<Lease, PeerError>; }

// a ReplyTo<Result<Lease, PeerError>> answers either way, exactly once:
token.reply(Err(PeerError::Disconnected));
// the caller sees Ok(Err(PeerError::Disconnected)): the request worked,
// the answer is "no"; Err(ActorError::..) stays the transport's.
```

**Send-only handlers.** A manual `impl Handler<M>` for a message whose
`Result` is `()` can leave out the reply parameter with `#[send_handler]` on
the impl; the impl answers `()` once `handle` returns (also after an early
`return`), so a `request` gets `Ok(())` rather than `ReplyDropped`. This is
the manual form of a `#[send_handler]` method in an `#[actor]` block:

```rust
#[send_handler]
impl Handler<Tick> for Poller {
    async fn handle(&mut self, _msg: Tick, ctx: &Context<Self>) {
        self.poll().await;
    }
}
```

**Pipe-to-self jobs** run work owned by the actor and deliver the result as a
message in a later turn (OTP's `Task.Supervisor.async_nolink` plus
`handle_info`). A gossip verdict checked off the actor, with a deadline, that
reports exactly one outcome per object even when the actor is at a bound:

```rust
#[send_handler]
async fn on_gossip(&mut self, msg: Gossip, ctx: &Context<Self>) {
    // Reserve first: on refusal nothing has been moved into the job yet.
    let opts = JobOptions::new().deadline(VERDICT_DEADLINE);
    let Ok(permit) = ctx.reserve_blocking_job(opts) else {
        return self.report(msg.id, Verdict::Ignore(Overloaded));
    };
    let Gossip { id, object } = msg;
    permit.pipe_blocking(move |_job| check(&object), move |res| Checked { id, res });
}

#[send_handler]
async fn on_checked(&mut self, msg: Checked, _ctx: &Context<Self>) {
    let verdict = match msg.res {
        Ok(outcome) => outcome,
        Err(JobError::DeadlineExceeded) => Verdict::Ignore(TimedOut),
        Err(_) => Verdict::Reject(CheckFailed), // a panic in `check`
    };
    self.report(msg.id, verdict);
}

// Delegation: the obligation and its credit stay here.
let token = reply.defer()?;
let downstream = other.send_request(Lookup(key), token.deadline()); // same deadline as our caller
ctx.forward(JobOptions::new(), token, |_| async move { downstream?.await })?;
```

- `ctx.forward` (tasks mode) is delegation with no message type or
  handler: the job's `Ok(value)` answers the caller in a later turn of this
  actor, fenced at stop as any job result is (an exit first answers
  `ActorStopped`). `Err(Overloaded)` answers `Overloaded`; any other error,
  a panic or the job's deadline drops the token (`ReplyDropped`). Use
  `ctx.pipe_reply` with your own `done` message when the answer needs the
  actor's state.

- Four calls, one per shape: `ctx.pipe` (async work), `ctx.pipe_blocking`,
  `ctx.pipe_reply` and `ctx.pipe_reply_blocking` (linked to a deferred
  reply). Each takes `JobOptions` first, built with `JobOptions::new()` and
  `.key(k)`, `.deadline(d)` (a `Duration`, `Instant` or `Deadline`),
  `.emit_credits(n)` and, for `pipe_reply*` only,
  `.cancel_on_caller_gone()`. The work receives the job's `JobCtx` by
  value (`|_| fut` when it needs neither cancellation nor emits).
- For async jobs (`pipe`, `pipe_reply`), `work` is a factory that runs at
  once, in the current turn: only the future it returns is the job. A panic
  before its `async` block is a handler panic, not `JobError::Panicked`,
  and a job the owner's exit refuses meanwhile has already run its factory.
  Keep preparation inside the `async` block. Blocking jobs run their whole
  closure on the job's thread, under the job's panic boundary.
- `done(outcome)` runs in the owner's turn. `JobOutcome<T>` is
  `Result<T, JobError>`; `Err` carries `JobError::Panicked` or
  `JobError::DeadlineExceeded`. `JobError` and `PipeError` are
  `#[non_exhaustive]`: match with a wildcard arm.
- `ctx.pipe*` reject at once at a bound (`PipeError`, never waiting) and drop
  `work` and `done`. When the caller must still produce a result,
  `ctx.reserve_job(opts)` / `ctx.reserve_blocking_job(opts)` take the
  admission first (owner running, a credit, and for blocking jobs a native
  slot) and return a permit whose `pipe` / `pipe_blocking` cannot fail.
  `pipe_reply*` errors hand the token back.
- `JobOptions::key` cancels the previous job with that key and
  fences its queued messages; `JobHandle::cancel` fences one job. Reuse a
  bounded set of keys: the last generation of each distinct key stays until
  owner shutdown to fence old queued results. `MAX_OUTSTANDING` bounds active
  obligations, not key history; leave per-request identifiers unkeyed.
- `JobCtx::emit_blocking` (and `emit` for async jobs) sends fenced messages,
  bounded by `JobOptions::emit_credits`; the terminal message is always last.
  `JobCtx::emit_at(at, msg)` (`emit_at_blocking` in blocking jobs) delivers
  at `at`, fenced and credit-accounted the same way: it never reaches a newer
  job's turn or a newer instance, it is dropped if the job is cancelled or
  replaced first, and the job's terminal message waits for it. An `at`
  already reached, or in the past, is an immediate emit (enqueued at the
  call, ahead of later emits): no need to branch to `emit` yourself. An
  `at` past `JobOptions::deadline` is accepted, not an error: if the
  deadline passes first it takes the notification and the emit is dropped
  at its instant (if the job finishes first, the emit and then the result
  arrive as usual).
- **Job deadlines are hard.** When `JobOptions::deadline` passes, `done` gets `DeadlineExceeded` at once, later
  emits fail with `JobGone` and the work's eventual result is dropped. The
  work itself keeps running (cooperative cancellation) and keeps its credit
  and native slot until it returns. For a **soft deadline** (stop starting
  new work, finish and deliver what is in hand), leave `JobOptions::deadline`
  unset and check the time in the work:

  ```rust
  let stop_starting_at = Instant::now() + SOFT_DEADLINE;
  ctx.pipe_blocking(JobOptions::new(), move |job| {
      let mut done = Vec::new();
      for item in batch {
          if job.is_cancelled() || Instant::now() >= stop_starting_at { break; }
          let out = prove(item);                 // a started item finishes
          let _ = job.emit_blocking(Proven(out.id)); // and is delivered
          done.push(out);
      }
      Summary::from(done)
  }, |res| BatchDone { res })?;
  ```

  `spawned_concurrency::Instant` (also `tasks::Instant`, `threads::Instant`)
  is the deadline clock: `std::time::Instant`, or the simulated clock under
  `--cfg spawned_sim`, so code need not depend on `spawned-rt`.
- **Bounds.** Each unlinked job holds one `MAX_OUTSTANDING` credit; blocking
  jobs also count against `Actor::MAX_NATIVE_JOBS` (default
  `min(4, available_parallelism)`).

  > **Size the native budget.** The default of at most 4 blocking jobs per
  > actor is easy to outgrow now that blocking jobs run on Tokio's blocking
  > pool: an actor that verifies, proves or does I/O in blocking jobs
  > usually needs tens or hundreds (one client port needed 352). Under load
  > the only symptom is `PipeError::NativeBudget` refusals; the first one
  > per actor instance is logged as a `native_budget_exhausted` warning.

  Set both in the macro,
  `#[actor(max_native_jobs = 64, max_outstanding = 4096)]` (or as `Actor`
  constants in a manual impl), and override them per supervised child with
  `ChildSpec::max_native_jobs(n)` / `ChildSpec::max_outstanding(n)`.
- **Executors.** In `tasks` mode async jobs run on the owner's runtime and
  blocking jobs on Tokio's blocking pool (`spawn_blocking` of the actor's
  group runtime, or the current runtime), still bounded by the native
  budget; a runtime that is dropped waits for blocking jobs still running,
  as with any `spawn_blocking`. `threads` mode offers `pipe_blocking`
  and `pipe_reply_blocking` on owned native threads (a reservation
  spawns the thread, parked until the job starts).
- Owner exit cancels every job; after death the jobs are joined, bounded by
  the cleanup deadline, and stragglers are reported (`unfinished_at_stop`).

Test a manual handler directly with `spawned_test::reply_pair()`, and run
code inside a live actor's turn (to start a job or inspect state) with
`spawned_test::tasks::in_actor` / `spawned_test::threads::in_actor`. Run the
[deferred replies example](../examples/capabilities/src/bin/deferred_replies.rs).

## Message Trait

The `Message` trait defines a message type and its expected reply type:

```rust
pub trait Message: Send + 'static {
    type Result: Send + 'static;
}
```

You rarely need to implement this manually — `#[protocol]` generates message structs that implement `Message` automatically. For cases where you need a standalone message without a protocol:

```rust
struct Ping;
impl Message for Ping {
    type Result = ();
}

struct GetCount;
impl Message for GetCount {
    type Result = u64;
}
```

---

## Error Handling

All actor communication can fail with `ActorError`:

```rust
#[non_exhaustive]
pub enum ActorError {
    ActorStopped(ExitReason), // The actor died before replying, with this final reason
    NoProc,                   // The actor was already gone when sent to (OTP noproc)
    RequestTimeout,           // A request exceeded its deadline (default 5s)
    ReplyDropped,             // The handler dropped the request unanswered
    Overloaded,               // The actor rejected the request at a bound
}
```

- `send()` returns `Err(NoProc)` once the actor is past its death point. While the actor is stopping (after a stop request, including during `stopped()`), `send()` still returns `Ok(())` and the message is dropped without being handled: `Ok` means accepted, not handled.
- `request()` returns `Err(ActorStopped(reason))` if the actor dies before replying, with the reason `wait_exit()` and monitors report (`Killed`, `Panic(..)`, the exit signal's reason, ...), `Err(NoProc)` if it was already gone, or `Err(RequestTimeout)` if the reply doesn't arrive in time. A request whose handler panicked is answered when the actor dies (after `stopped()`), not at once.
- `request_with_timeout()` lets you specify a custom timeout.

`ActorError` is `#[non_exhaustive]`. Classify it with the helpers instead of an exhaustive match:

| Variant | `target_gone()` | `is_timeout()` | `is_transient()` | `exit_reason()` |
|---|---|---|---|---|
| `ActorStopped(r)` | `true` | `false` | `false` | `Some(&r)` |
| `NoProc` | `true` | `false` | `false` | `None` |
| `RequestTimeout` | `false` | `true` | `true` | `None` |
| `ReplyDropped` | `false` | `false` | `false` | `None` |
| `Overloaded` | `false` | `false` | `true` | `None` |

`target_gone()`: retrying the same reference cannot succeed (look the actor up again; a supervisor may have restarted it). `is_transient()`: retrying the same target may succeed. `ReplyDropped` is neither: the actor is alive but its handler chose not to answer (a handler that means "not now, try again" answers `reply.overloaded()`, which is transient; a caller whose protocol retries dropped requests matches `ReplyDropped` explicitly). `ExitReason::is_abnormal()` is `false` only for `Normal` and `Shutdown(_)`, with or without a payload (`Killed` and `NoProc` are abnormal).

---

## spawned-rt

`spawned-rt` provides runtime abstractions used by `spawned-concurrency`. Users import it for `run()`, `sleep()`, and signal handling.

### tasks module (`spawned_rt::tasks`)

Wraps tokio primitives. Under `--cfg spawned_sim` every timer and task here
runs on the deterministic simulator (virtual time), so code that uses these
instead of `tokio::time` / `tokio::spawn` directly is testable with
`#[spawned_concurrency::sim_test]` (`cargo sim-test` in this repository;
`#[sim_test(sim_only)]` for a test that exists only under the simulator; see
[docs/TESTING.md](TESTING.md#seeds-and-decision-tapes-under---cfg-spawned_sim)):

| Item | Description |
|------|-------------|
| `run(future)` | Create a tokio runtime, initialize tracing, and block on the future |
| `block_on(future)` | Block on a future using the current tokio runtime handle |
| `spawn(future)` | Spawn an async task |
| `spawn_blocking(f)` | Spawn a blocking closure on tokio's blocking pool (inline, as one step, under the simulator) |
| `sleep(duration)` | Async sleep |
| `sleep_until(deadline)` | Async sleep until a `spawned_rt::time::Instant` |
| `timeout(duration, future)` | Wrap a future with a timeout |
| `interval(period)` / `interval_at(start, period)` | Periodic ticks (`Interval`, `MissedTickBehavior`), Tokio's semantics |
| `JoinSet` / `AbortHandle` / `JoinError` | A set of spawned tasks whose results are collected as they finish |
| `Runtime` | Tokio runtime (re-export) |
| `JoinHandle` | Handle to a spawned task |
| `CancellationToken` | Cooperative cancellation (from tokio-util) |
| `mpsc` | Multi-producer, single-consumer channel |
| `oneshot` | Single-use channel |
| `watch` | Watch channel for broadcasting state changes |
| `ctrl_c()` | Returns a future that resolves on Ctrl+C |

### threads module (`spawned_rt::threads`)

Wraps standard library primitives:

| Item | Description |
|------|-------------|
| `run(f)` | Initialize tracing and call `f()` |
| `block_on(future)` | Create a temporary tokio runtime and block on a future |
| `spawn(f)` | Spawn an OS thread |
| `sleep(duration)` | Block the current thread |
| `JoinHandle` | Handle to a spawned thread |
| `CancellationToken` | Cooperative cancellation with callback support: `on_cancel()` keeps a callback until cancellation; `register_on_cancel()` returns a `CancelRegistration` whose drop removes it (for waiters that finish first, such as timers) |
| `mpsc` | Multi-producer, single-consumer channel (wraps `std::sync::mpsc`) |
| `oneshot` | Single-use channel (wraps `std::sync::mpsc`) |
| `ctrl_c()` | Returns a closure that blocks until Ctrl+C. Supports multiple subscribers. |

See [Execution Modes and Backends](#execution-modes-and-backends) for choosing between
`tasks` and `threads`.

<a id="links-and-trapped-exits"></a>
<a id="links-and-trapped-exits-unreleased-main"></a>

## Links, monitors and exit signals

Exit signals follow Erlang/OTP (v0.8, [design](design/otp-exit-signals.md)).
Everything in this section works in both modes and across modes; use the
`threads` imports and synchronous hooks in synchronous mode. The
[exit_signals example](../examples/capabilities/src/bin/exit_signals.rs) runs
each rule below.

### Exit signals

`ChildHandle::exit(reason)` sends an exit signal from outside any actor
(`from` is `ActorId::EXTERNAL`); `ctx.exit(&target, reason)` sends it from
the calling actor; `ChildHandle::kill()` is `exit(ExitReason::Kill)`. The
target applies OTP's `exit_signal/2` rules, with the trap flag read when the
signal arrives:

| Signal | Non-trapping target | Trapping target |
|---|---|---|
| `Kill` | ends `Killed` | ends `Killed` (untrappable) |
| `Normal` | ignored | `Exit { from, reason: Normal }` queued |
| any other reason | ends with that reason after its current handler, without `stopped()`; its queue is discarded | `Exit { from, reason }` queued |
| from the target's parent | as above | a parent exit is queued (see [Parent exits](#parent-exits)) |

A kill supersedes any other reason until the actor's death point: an actor
already stopping (even inside `stopped()`) ends `Killed`, and a panic after
the kill does not replace it. `stopped()` is skipped if it has not begun; a
`stopped()` that is running finishes, since Rust cannot interrupt it. A
non-kill signal to a non-trapping actor that is already exiting replaces its
reason, unless it was killed; a signal after the death point does nothing.
Signals that arrive while `started()` runs take effect when it returns, with
the trap flag read then, so `ctx.trap_exit(true)` first thing in `started()`
covers them.

`stop()` and `stop_with_reason(r)` (on a `ChildHandle` or the
`Context`) are not exit signals. They are administrative stops, as
`gen_server:stop`: untrappable, `stopped()` runs, and the first stop's reason
wins over later stops. `stop_with_reason(ExitReason::Kill)` is such a stop
and ends `Kill`; only a `Kill` exit signal (`kill()`, `exit(Kill)`)
produces `Killed`.

### Links and trapped exits

Links are bidirectional. Use `ctx.link(&child_handle)` and
`ctx.unlink(&child_handle)` for existing actors, or
`child.start_link(&parent_ctx)`, which links before the child's `started()`
and makes the caller its parent. Repeated links and links to oneself are
no-ops. When a linked actor dies, each peer receives a link notice with its
final reason, under the same rules as an exit signal except that a `Kill`
notice is trappable: a non-trapping peer ignores `Normal` and otherwise ends
with the same reason, without `stopped()`, and propagates it to its own links.

Call `ctx.trap_exit(true)` to receive signals and notices through
`Actor::exit_received` instead:

```rust
use spawned_concurrency::{actor, Exit};
use spawned_concurrency::tasks::{Actor, Context};

struct Watcher;

#[actor]
impl Watcher {
    #[started]
    async fn setup(&mut self, ctx: &Context<Self>) {
        ctx.trap_exit(true);
    }

    #[exit_received]
    async fn peer_exit(&mut self, exit: Exit, _ctx: &Context<Self>) {
        tracing::warn!(actor = %exit.from, reason = ?exit.reason, "Linked actor exited");
    }
}
```

The hook is optional and defaults to doing nothing. `Down` carries the
monitor's `MonitorRef`, the monitored actor's `ActorId` (`actor`, OTP's
`Object`) and its reason; `Exit` carries `from` and `reason`. Both are
`#[non_exhaustive]`: match them with `..`. `Exit`, `Down` and
parent exits are ordinary mailbox messages: they queue behind messages already
there and never interrupt a running handler. A death notice follows every
message the dying actor sent earlier to the same receiver. A link notice is
queued before the dying actor's `wait_exit()` returns; a `Down` is queued by
the monitor shortly after.

A link or monitor made through a `Context` whose actor is already exiting (for
example from a helper that outlives it) is inert: no record and no notice.

### Parent exits

An actor's parent is fixed when it starts: the actor passed to
`start_link`, the supervisor of a supervised child, or the `ActorSystem` of
a standalone actor started in a group; a plain `.spawn()` actor has none. A signal
from the parent to a **trapping** actor is queued as a parent exit: when
dispatched, the actor exits with that reason (`Normal` included) and
`stopped()` runs; `exit_received` never sees it. A non-trapping actor treats
it as any exit signal.

### Owned children

A `start_link` child of a managed actor, admitted to a group of the same
`ActorSystem` (the default, since it inherits the parent's placement), is
**owned** by the parent's scope (v0.9, semantics S8). Ownership is a
lifetime, separate from the link:

- When the parent's exit is published, every owned child not already
  exiting is stopped with `Shutdown`, even after a `Normal` parent exit,
  which on its own (OTP link semantics) would leave a linked child running.
  An abnormal parent reason that reaches the child through its link is kept
  instead.
- From the parent's exit begin, after the parent's `shutdown_timeout` (5 s
  unmanaged default), every owned child still alive is killed, its own owned
  children included.
- The parent's generation, and its group slot, end only once every owned
  child has finished, so a supervisor restarting the parent never overlaps
  the old children.
- `unlink` does not end ownership.

A `start_monitor` child, an unmanaged one and one started in another
system's group are not owned. To let a child outlive its parent, start it
that way, or with `spawn`/`start`.

### Parent shutdown

Supervisor and system shutdown are the parent's `Shutdown` signal. A
non-trapping child ends `Shutdown` without `stopped()`. A trapping child
handles the messages queued before the shutdown, then runs `stopped()`
([`exit_pending()`](#when-stopped-does-not-run) reports the queued shutdown).
A child that has not reached its death point `shutdown_timeout` after its
signal is killed, and reported stuck after a second interval; a system kills
the actors left when its `grace` expires.

### NoProc

An actor is gone from its death point on, which comes right after `stopped()`
returns (or is skipped). After it:

- `ctx.link(&h)` delivers one `Exit { from: h, reason: NoProc }` to a trapping
  caller; a non-trapping caller receives that exit signal and ends `NoProc`;
- `ctx.try_link(&h)` returns `Err(NoProc)` and keeps no link;
- `ctx.monitor(&h)` delivers one `Down { reason: NoProc }`;
- `send`/`request` return `Err(ActorError::NoProc)`.

Before it, including while the target runs `stopped()`, links and monitors
register and fire with the final reason. `ChildHandle::exit_reason()` and
`wait_exit()` give the real reason once it is published, shortly after the
death point.

### Unlink and demonitor are fences

Once `ctx.unlink(&h)` returns, that link has no further effect on the caller;
once `ctx.demonitor(r)` returns, no `Down` of that monitor is queued or
handled: one already in the mailbox is dropped unhandled, as OTP's
`demonitor(Ref, [flush])`. An `Exit` already in the mailbox stays. Linking
again creates a new link that gets its own notice.

### Runtime drop

An actor whose runtime drops it (runtime shutdown, abort, never polled) ends
`Killed` in both modes, unless a reason other than `Normal` was already
requested. `stopped()` does not run; links receive `Killed` and monitors
`Down { reason: Killed }`.

Callers see the same final reason: see [Error Handling](#error-handling)
(`ActorStopped(reason)`, `NoProc`). Supervisor startup rules are in
[Construct fresh children after failure](#construct-fresh-children-after-failure).

---

## Execution groups and supervision

Available in v0.7.0. These are opt-in capabilities for async actors;
ordinary `.spawn()`, message types, handlers and protocols retain their behavior.
Parked async pools, persistent native actor-thread pools and parked Linux pinned
shards share the same ownership API. Supervisors support nested child specs,
OneForOne, OneForAll and RestForOne. Spinning remains experimental.

### Choose an owner and a worker budget

```rust
use spawned_concurrency::{system::ActorSystem, tasks::ActorStart};
use std::time::Duration;

// MyActor is your application-defined async actor.
let system = ActorSystem::new()?;
let critical = system.async_group("critical", 1)?;
let background = system.async_group("background", 3)?;
let actor = MyActor::new().with_options(&critical).start().await?;
let report = system.shutdown(Duration::from_secs(5)).await;
assert!(report.complete);
```

Groups own separate Tokio runtimes. ActorRef messages and requests cross those
runtimes normally; moving a reference does not move an actor or an I/O resource.
Use a small number of subsystem groups, rather than creating a pool per actor.
Construct groups during application setup: construction is synchronous and
fallible, and no actor is admitted to a failed group.

| Constructor | Actor execution | Admission and thread cost |
|---|---|---|
| `async_group_on(name, &Handle)` | Managed scopes on an existing Tokio runtime | No new async pool; caller keeps the shared runtime alive and driven through shutdown. One join coordinator; worker count describes shared capacity. |
| `async_group(name, workers)` | Cooperative actors on a multithread Tokio pool | Any actor count; `workers` async workers plus one runtime owner and one join coordinator. |
| `thread_group(name, workers)` / `thread_group_with_helpers(name, workers, helper_workers)` | Fixed native workers, one actor root per slot | At most `workers` live scopes; one shared helper runtime with one async worker by default (or the explicit helper budget), one owner and one join coordinator. Both worker budgets must be between 1 and 1024. Idle actors retain slots. Full admission returns `SystemError::Capacity`. |
| `pinned_group(name, cpus)` | One parked current-thread Tokio runtime per specified Linux CPU | Any actor count; one native runtime owner per CPU plus one join coordinator. Actors sharing a shard cooperate. |

Each system also has one control thread. Blocking helpers can create additional
Tokio blocking threads; these profiles do not impose a global thread or memory
limit. `worker_budget()` counts async workers, native actor slots, or pinned
shards respectively. `profile()` describes the resource model explicitly.

Pinned construction validates unique CPUs against the caller's allowed affinity
mask, then pins each owner before building its reactor. Failure unwinds all
started owners before returning an error. Hard affinity is Linux-only and does
not reserve exclusive CPUs. Use `group.shard(index)` to place a pipeline stage
or select a native worker slot; shared async pools have no stable shard index.
Explicit selection survives supervised restarts. Default placement may choose a
different shard for each generation. Pinned shards park when idle; no spin loop
or Flux broadcast/loss semantics are introduced.

```rust
let roots = system.thread_group("blocking", 4)?;
let cpus = spawned_rt::tasks::affinity::available_cpus()?; // Linux
let pipeline = system.pinned_group("pipeline", cpus.into_iter().take(2).collect())?;
let stage = MyActor::new().with_options(&pipeline.shard(0)?).spawn()?;
```

Actors started through `ctx.execution_group()` retain explicit pinned-shard placement. Native thread slots are exclusive, so a native actor’s context-derived group admits a new actor on any free slot instead of inheriting its occupied slot. Use `group.shard(i)` when reserving a particular native slot explicitly.

Native actor roots share a single async helper runtime, rather than creating a
runtime per actor. Handlers/hooks execute on their reserved native worker;
registered helpers and child factories execute on the shared helper runtime.
This supports blocking actor turns while async timers/I/O helpers keep running.
It is a persistent actor pool, not per-handler worker leasing. Helpers must finish
before a slot is reusable. Thread-local resources belong to the persistent worker,
not to each actor generation; they are destroyed when the group terminates.
Pinned handlers and helpers run on their assigned shard; blocking either can
stall the whole shard. Group completion waits for actual native owner joins,
including runtime teardown and thread-local destructors. Join failures are reported
in `ShutdownReport::group_failures`; `complete` means termination, not business success.
See the [runnable profile example](../examples/capabilities/src/bin/execution_profiles.rs)
and [backend studies](#execution-modes-and-backends). Published experiment ratios are not a performance
claim for this public implementation.

ActorSystem owns managed lifetimes. Cloned group/reference/context handles do
not retain live workers after successful system shutdown. Dropping ActorSystem
requests shutdown without blocking its calling thread; await `shutdown` when
cleanup completion matters. Keeping an incomplete report lets you await again:

```rust
let report = system.shutdown(Duration::from_millis(50)).await;
if !report.complete {
    eprintln!("unfinished groups: {:?}", report.unfinished_groups);
    let final_report = report.wait(Duration::from_secs(10)).await;
    // Report/escalate unfinished work if it is still incomplete.
}
```

Timeout closes admission and reports unfinished groups/actor scopes and observed exits.
An exited actor can still have an unfinished scope while registered helpers clean
up, so its ID may appear in both fields. System shutdown orders supervisor trees
and standalone actors together by reverse admission. The first shutdown deadline
bounds these serial waits; at expiry it signals the remaining targets and retains
all actual cleanup. Drop uses a five-second ordering grace. Later report waits do
not reopen admission or extend that initial ordering grace.
It does not kill native code or abandon runtime ownership. The cleanup coordinator
keeps closed owned runtimes alive until tracked work actually finishes, even if an
incomplete report is dropped. An uncooperative operation can therefore keep
threads/resources alive indefinitely; the host decides process-level escalation.

To adopt ownership incrementally, use
`system.async_group_on("client", &tokio::runtime::Handle::current())?` and
`actor.with_options(&group).spawn()`. Group shutdown closes admission and joins only managed
actors and their registered helpers. It leaves the borrowed runtime and ambient
`.spawn()`/`tokio::spawn` tasks running. Keep the runtime alive and driven until
cleanup completes; cloning a Tokio handle does not keep its runtime alive. On a
current-thread runtime, keep calling `Runtime::block_on` while awaiting shutdown.
Use an owned `async_group` for independent scheduling capacity and runtime
lifetime guarantees. Ambient `.spawn()` remains unmanaged, including inside a
managed handler; use `ctx.execution_group().start(...)` for owned child work.

The restart limit counts restart actions across the supervisor, as OTP's
intensity does: a OneForOne child retry is one, and a OneForAll/RestForOne
recovery round is one however many children it rebuilds (a six-child
OneForAll round needs one available grant). The round takes its grant when it
is selected, before the cohort is stopped; a replacement that fails inside the
round requests a new round, which takes another.

Retry capacity is checked and reserved before a backoff. An exhausted window
fails immediately, even if an older grant would expire during the proposed wait.
Concurrent children cannot reserve the same remaining capacity. A canceled or
superseded backoff releases its reservation; the rolling window records the
actual retry grant after the wait. `restart_scheduled` reports only a granted
replacement, after backoff and supersession checks, rather than promising a
replacement that may never be admitted.

### Shutdown diagnostics and ordering

An incomplete `ShutdownReport` includes `unfinished_actor_details`: ActorId,
ChildSpec name (or first successful managed registration), and Rust actor type.
An actor can already appear in `exits` while its registered helper keeps its
scope unfinished. Enable `spawned-concurrency/diagnostics` to also capture the
active message type and elapsed turn time. This costs a clock read and two accesses to a dedicated diagnostic slot
per managed turn, without locking lifecycle state or cloning scope ownership; it is disabled by default and independent of metrics
sampling. Idle actors, lifecycle hooks and helper-only cleanup have no active
message/turn age. Snapshots are approximate; no message payloads are retained.

Standalone actors stop in reverse admission order; there is no dependency DAG
API. For dependencies, declare children dependency-first in a supervisor, as in
[coordinated shutdown](../examples/capabilities/src/bin/coordinated_shutdown.rs).
That supplies reverse declaration order within that tree. Across independent
trees, close ingress and coordinate dependent subsystems explicitly.

### Construct fresh children after failure

```rust
use spawned_concurrency::supervision::{ChildSpec, RestartMode, SupervisorConfig};

let mut tree = system.supervisor(SupervisorConfig::default())?;
let service = tree.add(
    ChildSpec::new("service", &critical, |factory_ctx| async move {
        // This factory is invoked and polled on the assigned execution group.
        // Return a fresh, unstarted actor; loading durable state is application work.
        Ok::<_, String>(MyActor::new())
    }).restart(RestartMode::Transient)
)?;
let supervisor = tree.start().await?;
let current = service.current()?;
// After failure, explicitly resolve a generation greater than a saved snapshot.
let generation = service.snapshot().generation;
// let replacement = service.wait_for_generation(generation).await?;
let report = supervisor.shutdown(Duration::from_secs(5)).await;
```

A factory may return an error or panic. Registered construction helpers are
cancelled and joined before a replacement is retried, including when the
factory never returns an actor. Existing `started()` and `stopped()` hooks keep their signatures. Readiness
commits after `started()` returns and admission remains open; no ordinary handler
runs before that barrier. Enqueued startup messages are discarded if startup fails.
Calling `ready()` later reports that historical barrier, not current liveness.
If a managed actor's admission closes before `started()` begins, neither
`started()` nor `stopped()` runs; the unstarted state and queued messages are
dropped. This applies to standalone `start_on` actors as well as supervised
children. Resources acquired by a constructor must therefore be released by
Drop, not only by `stopped()`. Unmanaged `.spawn()` and synchronous
`threads` actors retain their behavior of running both hooks after an early
cooperative stop, provided startup itself succeeds.
Failed readiness waits for the actual startup outcome, so a non-returning hook
can keep it pending; use a timeout.

The initial start follows OTP's `start_link` (v0.8):

- A child's **first start** that fails for any reason (factory error or panic,
  panic or stop in `started()`, a missed `startup_timeout`, placement or group
  closure) fails `start()` whatever the restart mode; it is not retried. Retry
  in the application if a dependency may be briefly unavailable at boot.
- The started children roll back in reverse order, and `start()` returns its
  error only after every child is terminal (or `Failed` once its cleanup is
  stuck): `SupervisorError::FailedToStartChild { child, cause, rollback_failures }`
  with a typed `cause: Box<ChildStartError>` (`Factory`, `Start(StartError)`,
  `StartupTimeout { pending }`),
  or `StartupCleanupStuck`.
- A ready child that exits while later siblings are still starting is
  recorded; its exit is handled under the strategy once the whole tree is
  ready, as OTP handles a child's `'EXIT'` after `init` returns.
- A replacement that fails before readiness is a failed restart attempt and
  is retried under the restart policy and budget.

A child whose start returns `ignore` (OTP's `ignore`; v0.9) is not a failure:
`Init::ignore()` from `started()`, or a factory returning
`Ok(ChildStart::Ignore)` (`Ok(actor)` still works: `From<A> for
ChildStart<A>`). The spec stays with no running generation:

```rust
use spawned_concurrency::supervision::{ChildSpec, ChildStart, ChildState};

let metrics = tree.add(ChildSpec::new("metrics", &group, move |_| async move {
    if !enabled {
        return Ok::<_, String>(ChildStart::Ignore); // nothing is started
    }
    Ok(Exporter::new().into())
}))?;
let supervisor = tree.start().await?;              // an ignore completes the start
assert_eq!(metrics.snapshot().state, ChildState::Ignored);
// metrics.wait_ready() and current() return ChildUnavailable(Ignored) at once.
```

- It completes the child's first start: later siblings start, `start()`
  succeeds. `snapshot()` shows `ChildState::Ignored` with no `actor_id`.
- OneForOne never restarts it: it has no process that could exit (OTP's
  `undefined` pid).
- A OneForAll/RestForOne round that covers it starts it again with the
  cohort, in declaration order (OTP's `start_children` after
  `terminate_children`). A replacement that ignores inside a round completes
  the round's readiness barrier, so the later siblings still start.
- A Temporary child that ignores is removed (its state settles `Stopped`).
- It adds nothing to the restart budget: a replacement that ignores keeps the
  restart already counted for it.
- Supervisor shutdown finishes it at once.
- It is observed only once the ignoring instance is gone and its owned
  cleanup (factory helpers, jobs) joined; until then the slot is `Stopping`,
  and a cleanup that misses `shutdown_timeout` is stuck (V3) and fails the
  tree like any other.

A supervisor accepts only groups owned by its ActorSystem. ActorRefs can still
communicate between independent systems. Children start in declaration order
and shut down in reverse order. Startup
future cancellation requests rollback until readiness commits. After that
historical commitment, the tree remains ActorSystem-owned even if admission
closes before `start()` is polled to completion or the startup future is dropped.
Startup success does not promise continued liveness: inspect `failure()` or the
shutdown report for failures occurring after readiness, including before return.
Each spec has a startup and cleanup timeout (default five seconds). A stuck actor, startup
hook or registered helper fails the supervisor and suppresses replacements until
actual cleanup completes. There is at most one live generation per child slot.
Stop observation uses internal tokens/completion state, independently of ordinary
mailbox traffic. It does not interrupt a running handler. If a supervisor report deadline expires,
remaining siblings are also signalled before returning the incomplete report;
actual completion still waits for the stuck work.

Set `ChildSpec::startup_timeout` and `shutdown_timeout` explicitly for latency
sensitive services, for example 500 ms and 1 s with a 3 s overall system deadline.
Their defaults are each 5 s per attempt/generation, not shares of the overall
deadline. System deadline expiry signals remaining children and returns a report;
it does not kill Rust code or release resources before actual cleanup finishes.
Defaults cannot be derived from a deadline supplied only at future shutdown.

Supervision emits structured `tracing` events: `restart_scheduled` and
`restart_started` at INFO; `restart_budget_exhausted` and `supervision_give_up`
at WARN. Fields include `child`, `generation`, `reason` and an available error.
Enable an application tracing subscriber to collect them; Spawned installs none.

| Restart mode while supervisor is running | Normal / Shutdown (with or without a payload) | Panic / Kill / Killed / NoProc |
|---|---|---|
| Permanent (default) | Restart | Restart |
| Transient | Stay stopped | Restart |
| Temporary | Stay stopped | Stay stopped |

System/supervisor shutdown suppresses every restart mode. Stopping an individual
Permanent child while its supervisor is open intentionally restarts it. Use
supervisor shutdown to close the tree. `stop_with_reason(Shutdown)` commits Shutdown
before cooperative cancellation while preserving a previously committed cause;
actual handler or cleanup panics remain failures. Existing link propagation still
applies and can affect siblings explicitly linked by the application.
Receiver-owned cleanup discards queued envelopes individually during completion,
cancellation and unwinding in both modes. Queued messages and the actor state
are dropped after the death point, so a panicking destructor does not change
the exit reason; it is recorded in `child_handle.cleanup_failure()`, and a
Transient child whose reason is `Normal` or `Shutdown` restarts when its
cleanup failed. An actor dropped by its runtime ends `Killed`. Every accepted
queued request is answered before actor completion, even while ActorRefs
remain alive.

Async sends retain their channel fast path; receiver cleanup closes Tokio's
channel and receives through EOF without cooperative-budget deferral. Native
sends use a publication gate (two atomic operations per send, no per-send heap
allocation); receiver teardown closes it and waits for accepted sends before
emptying the channel. Cleanup is synchronous and cannot preempt a blocked user
Drop implementation or an unfinished send. This relies on unwinding:
`panic=abort`, an aborting panic hook, or multiple panicking fields in the same
user value cannot be recovered by the envelope boundary.

`ctx.stop_with_reason(ExitReason::Shutdown(None))` requests a cooperative shutdown
(`ExitReason::shutdown_with(why)` adds a payload, treated the same);
`ExitReason::Kill` requests an abnormal exit without panicking. Both modes finish
the current handler and run `stopped()`. The first stop's reason wins over later
stops; a panic, a kill or an untrapped exit signal before the death point still
replaces it. A transient supervisor restarts Kill exits but leaves Shutdown
exits stopped. `ctx.stop()` keeps Normal.

The default shared budget permits five retry attempts per rolling 30-second
window. Initial construction does not consume a retry; every subsequent attempt
does, including failed factories and normal replacements of Permanent children.
A zero retry budget fails immediately without waiting for backoff. Otherwise
retry accounting is stamped immediately before factory admission, after the
cancellable delay. Pending backoffs reserve capacity until admission or refund;
their reservations do not expire with the window. This also caps concurrent
pending retries when backoff exceeds the window. Completed grants expire with
the rolling window, so this is not a lifetime retry cap. Exhaustion fails the
whole supervisor and stops its remaining children. Backoff
is capped exponential with optional jitter, independently per child. With jitter,
`initial` is a cap rather than a minimum: `initial=1s` allows a first delay from
zero through one second, including 0.15–0.8s. Subsequent caps double up to
`maximum`; disable jitter for a delay equal to the cap. A stable
ready lifetime resets that child's exponent. Cleanup time is not healthy uptime.
Use `Backoff::seed` for reproducible policy tests, not security randomness.

`SupervisorConfig` and `Backoff` are `#[non_exhaustive]` (OTP's supervisor
flags grew in OTP 24, and so will these): build them with the setters,

```rust
let config = SupervisorConfig::new()
    .strategy(SupervisorStrategy::OneForAll)
    .max_restarts(3)
    .restart_window(Duration::from_secs(10))
    .backoff(Backoff::new().initial(Duration::from_millis(50)).jitter(false));
```

or assign the public fields of a `default()` value.

### Recovery strategies and nested trees

Set `SupervisorConfig::strategy` explicitly; OneForOne remains the default.

| Strategy | After a restartable child exits |
|---|---|
| OneForOne | Replace that child only. |
| OneForAll | Stop the child cohort, then rebuild it in declaration order. |
| RestForOne | Stop that child and all later declared siblings, then rebuild those in order. |

Cohorts stop in reverse order and wait for **all affected scopes** to finish
before constructing any replacement. Stop/cleanup deadlines fail the tree instead
of overlapping generations. Temporary collateral children stop without replacement;
other collateral children are reconstructed even if their own exit was a normal
shutdown. Non-restartable origin exits do not initiate a cohort. Concurrent failure
notifications are coalesced into a bounded per-child pending set, with one recovery
cohort at a time. A late old-generation failure is absorbed by its assigned
round. A new upstream failure interrupts reconstruction and starts a fresh
cleanup round, so dependent factories cannot hold recovery behind a dead upstream.
Initial startup is serial and does not retry a failed first start. If an
already-ready dependency exits before the whole tree commits readiness, its
exit is deferred until then and handled under the strategy, so it is not
replaced alone underneath initializing children.

The rolling restart budget charges every subsequent factory invocation, including
collateral reconstruction and failed constructors. For a large OneForAll tree,
configure `max_restarts` to accommodate the whole cohort. The origin uses its
backoff; collateral children incur no extra exponent delay. Shutdown interrupts
pending backoff and reconstruction.

`SupervisorBuilder::add_supervisor(SupervisorSpec::new(name, &group, config, configure))`
adds an ordered subtree slot. The configure closure declares a fresh child set for
each subtree generation; async setup belongs in the child factories. Its placement
group hosts an internal lifecycle adapter and declaration callback. An async group
is usually the right adapter placement so it does not occupy a scarce native slot.
Leaf specs can use other groups within the same ActorSystem.
Use this API for parent-owned recovery. Calling a separate builder's public
`start()` inside a factory registers an independent ActorSystem root; it does
not attach that tree to the factory's parent supervisor.

A failed subtree escalates through the adapter to its parent's restart policy.
The adapter's ownership lease persists until all descendants actually finish,
including startup cancellation and blocking helper cleanup after adapter exit.
Late descendant cleanup failures are retained in the parent and system reports;
they fail the parent rather than reporting a clean shutdown.
Subtree generation replacement never implies durable state recovery. Old
`Supervisor` handles remain attached to their old tree; resolve the current tree
through `SupervisedSupervisor::current()` or `wait_for_generation()`.
See the [nested example](../examples/capabilities/src/bin/supervision_tree.rs).

### References and effects

A restarted actor has fresh state, a fresh mailbox and a fresh ActorId. Old
ActorRef/Recipient values remain attached to the stopped instance. `current()`
returns a ready instance or an unavailable state; `wait_for_generation(n)` waits
for a ready generation strictly newer than `n`. Either can race with a later
failure, so delivery errors remain normal outcomes. Snapshot generations count
construction attempts, including failed attempts before an ActorId exists.
Snapshots are asynchronous diagnostics and may briefly show Running after a stop
signal; `current()` already rejects lookup when supervisor admission closes.

Queued messages are discarded, incomplete request channels fail when their owner
is dropped, and caller timeouts can occur earlier. No messages are replayed.
Effects already performed are not rolled back. Supervision supplies neither
automatic durable state recovery nor exactly-once effects.

### Owned helpers and registrations

`Context::spawn_helper` and `spawn_blocking_helper` require an actor started with
`with_options(&group)` (or by a supervisor). An ambient `.spawn()` returns
`SystemError::UnmanagedActor` from these methods, even inside a Tokio runtime.
Use an ActorSystem to establish cleanup ownership; no detached fallback is used.

Managed `Context` and `FactoryContext` offer `spawn_helper` and
`spawn_blocking_helper`. Dropping the returned join handle does not detach scope
ownership. Async helpers are cooperatively cancelled on actor stop; running
blocking helpers cannot be aborted and retain cleanup ownership until their
native closure returns. Helpers report cancellation/panic via `HelperError`.
Rejected helper admission returns an error. System/supervisor shutdown closes
helper/timer/monitor/registration admission for the whole managed tree immediately,
including earlier actors awaiting their stop turn. Those actors may still serve
ordinary requests, but must handle helper rejection. Prepare shutdown resources
in advance; this is stop-and-join, not an admission-preserving drain mode. Never synchronously wait for a helper
on the sole async worker it needs in order to make progress.

Framework timers, stream listeners, deferred message helpers and monitor waiters
use the managed actor's group even when registered from another runtime or a
plain thread. Their existing infallible APIs return inert/cancelled work after
closure, with no ambient fallback. Aborting their task handle releases its scope
ownership after payload destruction. Legacy timers remain tied to the old
instance; they never retarget a replacement.

`ctx.register_name(name)` owns a registry guard until that generation's actor and
registered helpers finish cleanup. Guard removal checks an ownership nonce so
an old generation cannot delete a newer registration. Named registry instances
and transparent reference rebinding are not implemented.

Arbitrary `tokio::spawn`, nested blocking/native work and ambient `.spawn()` do not
automatically enroll in a scope. Track them explicitly or accept their unmanaged
lifetime. An ambient actor created inside a group may be aborted by runtime
teardown without running `stopped()`. Actor `join()` still waits for that actor;
use supervisor/system shutdown to await registered helpers and runtime teardown.

### Run the examples

- [Execution groups](../examples/capabilities/src/bin/execution_groups.rs): router/worker cross-group request, target-group helper and owned shutdown.
- [Execution profiles](../examples/capabilities/src/bin/execution_profiles.rs): fixed native capacity, shared helpers and parked CPU placement.
- [Supervision tree](../examples/capabilities/src/bin/supervision_tree.rs): nested recovery with OneForAll/RestForOne.
- [Supervision recovery](../examples/capabilities/src/bin/supervision_recovery.rs): crash, new identity/fresh state, stale reference failure and explicit replacement lookup.

```sh
cargo run --locked -p spawned-capability-examples --bin execution_groups
cargo run --locked -p spawned-capability-examples --bin execution_profiles
cargo run --locked -p spawned-capability-examples --bin supervision_tree
cargo run --locked -p spawned-capability-examples --bin supervision_recovery
```

The [design contract](design/execution-groups-supervision.md) records the fuller
boundaries. [Failure tests](TESTING.md#managed-execution-and-recovery-main-unreleased)
exercise readiness, cancellation, rollback, restart limits and incomplete cleanup.
These APIs do not establish a full-client performance improvement; measure actual
application workloads with equal resource budgets.

To test how your application survives framework-level faults (a failing child
factory, a slow `stopped()`, a stop racing a restart, a placement failure),
enable the test-only `failpoints` feature in dev-dependencies and arm named
sites from tests; see [failpoints](TESTING.md#failpoints). Never enable it in
production builds.

## Introspection

What is each actor doing, and what is it linked to? `info()` answers that
on a live process, the way OTP's `process_info/1` does
([design](design/introspection.md), semantics section 13). It is free on the
default path: nothing is added to send, dispatch or a turn.

```rust
use spawned_concurrency::introspection::Lifecycle;

let info = actor.info(); // on an ActorRef, a Context or a ChildHandle
println!("{} {} {:?} {:?}", info.id, info.actor_type, info.label, info.lifecycle);
if info.lifecycle == Lifecycle::InTurn { /* busy with a turn */ }
```

`info()` is **out of band**: it reads shared state and short metadata locks
and never queues behind the mailbox or waits for a turn, so it answers while a
handler is wedged (an ordinary request would time out). Each field of one
`ActorInfo` is read once, not all at one instant.

| Field | Meaning (OTP) |
|---|---|
| `id`, `actor_type` | identity and `type_name` (`initial_call`) |
| `label` | set with `ctx.set_label(..)` (OTP 27 `proc_lib:set_label`) |
| `name` | the first registry name the actor holds (`registered_name`); a value stored with plain `registry::register` is not tied to an actor |
| `lifecycle` | `Starting` (in `started()`), `Idle`, `InTurn`, `Exiting` (exit began; `stopped()` may run), `Dead { reason, published }` |
| `trap_exit`, `links`, `monitors` | as in OTP; `ChildHandle::links()` and `monitors()` list the ids |
| `parent` | `None` (bare start), `Actor(id)` (`start_linked`), `System` (an execution group or a supervisor) |
| `supervisor` | `ChildSpec` name, generation and restarts of a supervised instance |
| `system`, `placement` | the `ActorSystem` (`system.id()`) and the backend or execution group |
| `deferred_outstanding`, `jobs_running` | live `ReplyTo` tokens and running pipe-to-self jobs |
| `activity`, `mailbox` | tier 1, with the `introspection` feature (below); `Unavailable(Feature)` without it |

`Dead { published: false }` is the window between the death point and
publication: every caller is already answered and sends get `NoProc`, but the
state's destructor (or a queued payload's) is still running, so `wait_exit()`
is not ready yet. A destructor that hangs shows up here.

**Tier 1: what the turn is and how much is queued.** With
`features = ["introspection"]`, `info()` also answers "stuck on what, for
how long, with how much queued":

```rust
use spawned_concurrency::introspection::{ActivityKind, Rank};

let info = actor.info();
if let Some(activity) = info.activity.value() {
    // kind: Started, MessageTurn, ExitReceived, Status, Stopped or Idle
    println!("{:?} turn {} handling {:?} for {:?}",
        activity.kind, activity.turn.0, activity.message, activity.age);
}
if let Some(mailbox) = info.mailbox.value() {
    println!("{} queued ({} accepted, {} dequeued, {} discarded)",
        mailbox.len, mailbox.accepted, mailbox.dequeued, mailbox.discarded);
}
// recon-style rankings over a process-wide snapshot:
let deepest = spawned_concurrency::introspection::snapshot().top(Rank::MailboxLen, 10);
```

The activity is one consistent read of the current (or last) turn: its id
(one per activity, `started()` is 1), the message type, the age, and for
tasks-mode actors whether the turn is inside a poll (`InPoll { age }`, a
handler blocking its thread) or suspended at an await. Ages come from a
5 ms clock and are for display. The cost is a few relaxed stores per turn
and per poll, and one relaxed increment per send; without the feature none
of it is compiled. The old `diagnostics` feature is now an alias of
`introspection` (its `ShutdownReport` message type and turn age read the
same slot).

**The stall watchdog.** With `introspection`, a watchdog on its own OS
threads reports what is stuck while it is stuck, as `spawned::stall`
WARN events:

```rust
use spawned_concurrency::introspection::{Watchdog, WatchdogConfig};
use std::time::Duration;

// Keep it alive: dropping it stops sampling.
let watchdog = Watchdog::start(
    WatchdogConfig::new()
        .long_turn(Some(Duration::from_secs(10)))    // D2: any turn or hook
        .long_poll(Some(Duration::from_millis(100))) // D1: one poll on a shared async worker
        .long_mailbox(Some((10_000, 1_000)))         // D4: report at 10k queued, clear at 1k
        .starvation(Some(Duration::from_millis(250))), // D3: a runtime too busy to run a probe
)?;
```

These are the defaults. Every async and pinned group of a live
`ActorSystem` is probed for starvation until a completed shutdown retires
it; add other runtimes with `watchdog.probe_runtime(handle, "name")`. A
runtime is probed and reported once, however many groups or names share it.
Each stall is reported at its threshold, at 2x and 4x (a long mailbox at
2x and 4x its `enable` length) and once when it ends, naming the actor, its label,
the activity, the message type and its group; `dump_dir` also writes the
process snapshot as JSON (at most once a second, the newest 16 kept), and
with `metrics` the `spawned_watchdog_*_total` counters count reports. A
`tracing` subscriber that blocks never stops sampling: reports past
`report_capacity` are dropped and counted in `watchdog.stats()`. By
default it only reports: nothing is stopped.

**The fenced kill (opt-in).** With `kill_after`, an actor whose turn or
hook the watchdog has seen open for that long is killed (`Killed`):

```rust
let watchdog = Watchdog::start(
    WatchdogConfig::new().kill_after(Some(Duration::from_secs(30))),
)?;
```

Only long turns are killed (a long poll can be legitimate CPU work), and
the age is the watchdog's own observation. The kill is fenced to the exact
activity it observed: if that turn ended or a new one began in between,
nothing happens and the report says `kill_skipped`; otherwise it says
`kill_committed`. Spawned cannot preempt Rust code, so a committed kill
takes effect when the wedged turn returns (or panics, or its runtime is
dropped): the final reason is then `Killed` whatever the turn did,
nothing queued is handled, `stopped()` is skipped (a `stopped()` already
running finishes), and links, monitors and supervisors see `Killed`, so a
supervisor restarts the child as usual. A turn blocked forever is
reported but not freed; isolate such work instead. `watchdog.stats()`
counts kills, and with `metrics` `spawned_watchdog_kills_total` and
`spawned_watchdog_kills_skipped_total` do.

A type sets its own limits; unset ones use the watchdog's:

```rust
#[actor(protocol = ChainProtocol, stall(long_turn = "3s", long_poll = "off", kill_after = "off"))]
impl BlockChain { /* ... */ }
```

`kill_after = "30s"` opts one type into the kill under a watchdog that
does not kill; `kill_after = "off"` keeps a type out of it.

In tests, `Watchdog::manual(config)` has no threads and samples on
`check_now()`; under the simulator it runs on virtual time and leaves the
schedule unchanged (a check that kills changes the run, and replays
identically for the same seed).

Label actors that exist in large numbers so operators can tell them apart:

```rust
async fn started(&mut self, ctx: &Context<Self>) {
    ctx.set_label(format!("peer {}", self.peer_id));
}
```

A label is for people and tools, not for lookup (use the
[registry](#registry)). Setting one takes a short lock at that call only.

### State and status (`get_state`, `get_status`)

`info()` never touches the actor's state. To read the state itself, ask the
actor, like OTP's `sys:get_state` and `sys:get_status`:

```rust
let peers = actor.get_state(|server| server.peers.len()).await?;   // tasks
let report = actor.get_status().await?;          // StatusReport { info, state }
let slow = actor.with_request_timeout(Duration::from_secs(1)).get_state(|s| s.height).await;
// threads: actor.get_state(|s| s.height).unwrap()
```

These run in a **status turn**: queued behind the messages already in the
mailbox and run between handler turns, so the callback sees a consistent
`&A`. On a stuck actor they time out (5 s by default) like any request; use
`info()` there. Outcomes: the value, `RequestTimeout`, `ActorStopped(reason)`
(the actor died with it queued), `NoProc` (it was already dead) or
`CallbackFailed` if the callback (or the state formatter) panicked (its message is
logged at WARN, target `spawned::status`, with `actor_id`, `actor_type`,
`label` and `error`).
A panicking callback does not end the actor, and nothing it did is undone. A
status request whose caller already gave up is skipped when its turn comes.
Status turns take no deferred-reply credit and are not counted as messages
by `metrics`. A `ChildHandle` has `get_status()` and
`get_status_with_timeout(d)`.

`get_status()` returns the actor's `info()` (as it was between turns) and its
state, **redacted by default**: status reports reach operators and logs. An
actor opts in with `#[actor(inspect)]` and an `Inspect` impl (OTP
`format_status/1`), or `#[actor(inspect = debug)]` for its `Debug` form:

```rust
use spawned_concurrency::introspection::Inspect;

impl Inspect for PeerTable {
    fn format_status(&self) -> String {
        format!("{} peers, {} banned", self.peers.len(), self.banned.len())
    }
}
#[actor(protocol = PeerTableProtocol, inspect)]
impl PeerTable { /* ... */ }
```

Formatted state over 64 KiB comes back `StateView::Truncated`.

### Supervision trees (`which_children`, `count_children`, `tree`)

A running `Supervisor` lists its children as OTP's supervisor does:

```rust
for child in supervisor.which_children() {
    println!("{} {:?} gen {} restarts {} actor {:?}",
        child.key, child.state, child.generation, child.restarts, child.actor);
}
let counts = supervisor.count_children();   // specs, active, supervisors, workers
let tree = supervisor.tree();                // the whole subtree, expanded
```

Each `ChildInfo` row is read under that child's lock; rows of one call can
come from different instants. `actor` is the live instance (starting, ready
or stopping), `None` between instances. `tree()` copies each level's rows
and live instances, releases every lock, then expands them: a worker node
is that instance's `info()`, a nested supervisor node its own `tree()`,
`Unavailable(Starting)` for a nested supervisor whose instance is still
starting its children, and `Unavailable(Dead)` when there was no live
instance. A node always belongs to
the generation of its row. `SupervisedChild::info()` is one child's row.
Name a supervisor with `SupervisorConfig::name` (a nested one defaults to its
`SupervisorSpec` name).

Supervisors also emit `spawned::supervisor` events (OTP's SASL supervisor
reports): `child_terminated` (WARN, an unexpected exit), `child_restarted`
(INFO; `child_terminated`'s `action` is what the restart budget decided:
`restart`, or `shutdown` when the intensity limit stops the supervisor), and
at ERROR `start_failed`, `restart_intensity_reached` and `shutdown_error` (a
child that missed its shutdown time when the supervisor stopped it, at
shutdown or in a OneForAll or RestForOne round: `killed` when it is killed,
then `stuck` if the kill does not end it within another interval), with the
fields `supervisor`, `system`, `child`, `generation`, `reason`,
`restarts_in_window`, `max_restarts`, `window_ms`, `action`.

A `stuck` child is where Spawned differs from OTP on purpose: OTP's
`brutal_kill` ends a process that ignores its shutdown and the supervisor
carries on. Spawned kills it too, but Rust cannot preempt a task or thread
stuck in code that never yields, so the kill takes effect only when that code
returns, and a slot whose child the kill does not end fails the supervisor
instead of being reused (semantics V3).

### Listing every actor (`processes`, `snapshot`)

With the `console` feature (in `default`), a process-wide table lists every
actor, bare or managed, from its start until its exit is published (OTP
`erlang:processes/0` and `process_info/1` by pid):

```rust
use spawned_concurrency::introspection;

for id in introspection::processes() {            // sorted by ActorId
    if let Some(info) = introspection::info(id) { // None once published
        println!("{id} {} {:?}", info.actor_type, info.lifecycle);
    }
}
// Keyset pages (at most introspection::MAX_PAGE = 1,000 per call):
let mut after = None;
loop {
    let page = introspection::actors_page(after, 100);
    // ... page.actors ...
    match page.next { Some(last) => after = Some(last), None => break }
}
let snapshot = introspection::snapshot();   // systems, groups, trees, bare actors
std::fs::write("actors.json", snapshot.to_json())?;
```

`snapshot()` holds every live `ActorSystem` (its groups with their actors,
and its root supervisors' `tree()`) and the bare actors in `unmanaged`, in
the spirit of an `erlang:system_info` dump. Without the `console` feature
there is still the tier 0 view of one system: `system.actors()`,
`system.snapshot()`, `group.actors()` and `group.snapshot()`.

Listings are in `ActorId` order. An actor alive for the whole call appears
exactly once (a page walk included), one starting or ending meanwhile may or
may not; one between its death point and publication reads
`Dead { published: false }`. Each row is read out of band like `info()`; the
listing is not one instant. `ChildHandle::is_alive()` is false from the death
point.

`to_json()` (on `ActorInfo`, `ActorPage` and `Snapshot`) writes one line of
the console's JSON (schema `introspection::SCHEMA`): every `u64` is a
string, a field that cannot be given is `{"unavailable":"feature",...}`,
never `null` or missing. The cost is one shard lock when an actor starts and
one when it is published, nothing on send, dispatch or a turn; turn
`default-features = false` (or drop `console`) to compile it out. The
console socket that serves this data (`SPAWNED_CONSOLE=off` turns it off;
the tables stay) comes in a later release step.

### Crash reports

An actor that ends with an abnormal reason it produced itself (a panic in
`started()`, a handler or `stopped()`, or a self-exit such as
`ctx.stop_with_reason(ExitReason::Kill)`) emits one `tracing` event at
`ERROR` with target `spawned::crash`, once every caller is answered and before
its state is destroyed (OTP's `proc_lib` crash report). A clean exit
(`Normal`, `Shutdown`) is not reported, nor is a reason that a kill, an
untrapped exit signal or a runtime drop imposed on the actor: as in OTP, a
process killed by a signal runs no code. The fields are a contract (stable
from 1.0): `actor_id`, `system`, `actor_type`, `label`, `name`, `reason`,
`ancestors`, `generation`, `group`, `links`. Select them with
`RUST_LOG=spawned::crash=error`.

## Metrics

Enable the optional `metrics` feature on `spawned-concurrency` (available in v0.6.0):

```toml
spawned-concurrency = { version = "0.9", features = ["metrics"] }
```

The default build compiles out collection, timing metadata and response observers.
No handler, protocol, message or result type needs changing. Metrics do not change
request timeouts, cancel queued work, restart actors or change mailbox capacity.

Configure before starting actors or constructing observed requests:

```rust
use spawned_concurrency::metrics::{self, Config};

metrics::configure(Config::new().timing_sample_every(16)).unwrap();
// Counters include every operation; one in 16 observations gets timing samples.
let snapshot = metrics::snapshot();
let prometheus_text = metrics::render_prometheus();
```

Default sampling is 1 (all timings). Use 0 for counters/gauges without clocks or
histogram observations. Configuration is process-wide. The one-time `configure` call returns
`Err(config)` if already initialized. The opt-in composable API below can merge
requirements later, including with a policy previously set by `configure`.

For embedded components that initialize independently, use
`metrics::configure_composable(Config::new().timing_sample_every(16))` instead.
It can be called after actors start. The smallest nonzero interval requested by
any component wins; zero means “I only require counters” and never disables
another component's timings. Requirements last for the process lifetime. Instrumentation initially samples every observation until an explicit policy
is supplied; that implicit default is not a competing component requirement.
A zero policy in the host can disable clocks until components opt into timings. Inspect the
effective policy with `metrics::configuration()`. This composes sampling, while
counters and histograms still aggregate the whole process.

### What is measured

| Measurement | Definition |
|---|---|
| Mailbox depth | Waiting user envelopes, including submissions in progress; excludes the active handler and internal Exit/Shutdown controls. Read an individual actor with `actor.mailbox_depth()` or `actor.context().mailbox_depth()`. The snapshot gauge sums all actors. |
| Queue wait | Sampled submission to handler start, including transport/scheduler delay. Submission timing begins before channel publication. |
| Handler duration | Sampled dispatch to completion, panic or future destruction; includes awaited time, not just CPU time. Lifecycle hooks and internal exit callbacks are excluded. |
| Request latency | Caller-wrapper lifetime to observed reply, timeout, actor-stop error or caller cancellation. Includes time awaiting a reply, including scheduling. |
| Request outcomes | Started, active, replied, timed out, actor stopped, and caller cancelled. Transport replies are successful even if the application result itself contains an error. |
| Lifecycle | Actor instances admitted, active, and exited by Normal/Shutdown/Panic/Kill; handler starts, active handlers, completions, panics and interrupted futures. |
| Delivery accounting | Enqueue acceptance/rejection, discarded queued messages, replies sent to channels, and reply receivers already dropped. Enqueue success does not promise handling or durable delivery. |
| Deferred replies (`spawned_deferred_*`) | `deferred_tokens_total` (successful `defer()`), `deferred_pending` (open slots with a live token, all actors), how each deferred slot ended: `replied`, `expired` (its deadline), `dropped`, `stopped` (owner exit or death), `abandoned` (caller gave up), each `_total`; `deferred_overloaded_total` (every `Overloaded` answer, at `defer()` or `ReplyTo::overloaded`); `deferred_reply_latency_seconds`, a sampled histogram from `defer()` to a delivered reply. |
| Jobs (`spawned_jobs_*`) | `jobs_started_total` (admitted), `jobs_running` (executing, cancelled or timed-out work included), terminal notifications `jobs_completed_total`, `jobs_panicked_total`, `jobs_deadline_exceeded_total`; `jobs_cancelled_total` (cancelled while still running: handle, key replacement, owner exit, caller give-up); `jobs_fenced_total` (job messages dropped at dispatch); `jobs_rejected_total` (at the credit bound or the native budget); `jobs_emits_total`; `jobs_unfinished_at_stop_total` (still running at the owner's cleanup deadline). |

Counters end in `_total`. Duration histograms use fixed nanosecond buckets
internally and seconds in Prometheus export; their count/sum/max describe sampled
observations only. Counts are not multiplied by the sampling rate. Do not compare
sampled histogram counts to total request counters as if every request was timed.
Sampling is deterministic round-robin per message/request category, not random;
periodic traffic can bias samples. Quantiles are bucket-based estimates.
Each exported `*_max` is a separate gauge holding the sampled lifetime maximum;
it is not a histogram component or a rolling-window maximum.

Mailbox depth reserves accounting before publication to avoid consumer races.
A stalled producer may temporarily appear in depth before send acceptance. A
failed send rolls that reservation back and increments rejection. This is not a
transactional channel-length API. Counters/gauges are independent atomic reads;
conservation relationships apply after operations quiesce:

- accepted messages = handled + discarded + waiting;
- handled = completed handlers + panicked handlers + aborted handlers + active;
- observed requests = replied + timed out + actor stopped + cancelled + active;
- spawned actor instances = exited + active.
- deferred tokens = replied + expired + dropped + stopped + abandoned +
  pending (an `Overloaded` defer takes no token);
- started jobs = running + jobs whose execution ended (a job's terminal
  notification is completed, panicked, deadline exceeded, or none when it was
  cancelled first).

An actor is active from creation of its lifecycle guard until terminal cleanup,
including waiting for a blocking-pool slot, `started()` and `stopped()`. A runtime
abort before its first poll still closes lifecycle and mailbox accounting. A
handler future destroyed without returning an outcome counts as aborted; this
does not imply its business effects were rolled back. Native blocking handlers
still stop cooperatively.

### Retained internal structures

These gauges count what spawned itself keeps in memory, so an operator can
tell from one scrape whether memory growth is inside the framework: a gauge
that climbs with uptime while the actor and request counts stay flat points
at a leak (or an application that holds framework objects), with no heap
profiling build. Each one is counted where its structure is created and
destroyed (a zero-sized field in the structure: one relaxed atomic at each
end, no lock), except the deadline service's two sizes and the disposal
pool's three, read at scrape under the service's or the pool's own lock. All
of them are compiled out without the feature.

| Gauge (`spawned_*`) | Counts | Returns to baseline when |
|---|---|---|
| `reply_slots_alive` | Reply slots of requests (`request`, `send_request`, protocol calls): held by the envelope, the handler's `PendingReply`/`ReplyTo` and the caller's receiver. | Every holder is gone; a stored, never-awaited `ReplyReceiver` keeps its slot. |
| `reply_tokens_alive` | `ReplyTo` tokens (deferred obligations), answered or not. Unlike `deferred_pending`, a token whose caller already got an answer (expired, abandoned) still counts until it is dropped. | Tokens are answered or dropped. |
| `pending_replies_entries` | Entries in every `PendingReplies` table, terminal entries not yet purged included. | Entries are taken, drained or purged by the next insert, or the table is dropped. |
| `reply_registries_alive` | Per-instance reply registries: one per live actor instance, kept while anything references it (an `ActorRef`, a `ReplyTo`, a job). | Every handle to dead instances is dropped. |
| `deadline_heap_entries` | Entries in the per-instance deadline heaps (deferred tokens, raw receivers awaited while pending, job deadlines and `emit_at`), stale and superseded entries not yet compacted included. | Entries are due, compacted (when stale entries outnumber live ones), or the owner dies. |
| `deadline_service_entries` | The process-wide deadline service's queue, superseded entries and entries of dead owners included (dropped when due, or compacted at twice the live owners plus 64). | Their deadlines pass. |
| `deadline_service_actors` | Owners the deadline service will visit. | Their earliest deadline is serviced or the owner dies. |
| `jobs_alive` | Job states (`pipe`, `pipe_blocking`, `pipe_reply*`): running work, a held or queued result, a `JobHandle` or a queued job message keeps one. `jobs_running` counts only executing work. | The job ended and its handle and messages are gone. |
| `monitors_alive` | Entries in observers' monitor tables: active monitors and `Down` notices queued but not yet handled. | Monitors are demonitored, their `Down` is handled, or the observer exits. |
| `link_records_alive` | Link records (two per link, one per pending late `NoProc` notice), including records taken at a death point until their notices are delivered. | Links are removed or either end exits. |
| `registered_names` | Names in the global registry (`registry::register`, `register_owned`, `ctx.register_name`). | Names are unregistered (managed names: when the owner's cleanup ends). |
| `timers_alive` | `send_after` / `send_interval` timers whose task or thread is still running (with it, in `threads` mode, its callback registrations on the actor's and its own stop tokens). | Timers fire or are cancelled, or the actor stops. |
| `disposal_queue_entries` | Items the deadline service handed to the disposal workers (wake-ups and payload drops an expiry released) not yet taken by a worker. Above zero for long only while every worker is busy at the cap. | Workers take them. |
| `disposal_workers_alive` | Disposal worker threads, busy or idle (a starting one included). At most 64. | Idle workers retire after their 10 s keep-alive. |
| `disposal_workers_idle` | Disposal workers waiting for work. | Idle workers retire after their keep-alive. |

`spawned_disposal_workers_capped_total` counts the times every one of the 64
disposal workers was busy when more work arrived (once per episode, with the
`disposal_workers_capped` warning): wake-ups and payload drops queued behind
blocked callbacks. A rising count means user wakers or destructors block.

Gauges are process-wide sums and never labelled. They have idle baselines
above zero (the detached registry, registered names an application keeps, an
interval timer, disposal workers within their keep-alive): compare against
the same process at rest, or alert on growth. Process-wide one-time
structures (the deadline-service thread, the global registry map) are not
counted.

### Caller and raw receiver boundaries

Direct `ActorRef::request`, `Context::request`, and erased-recipient `request`
measure from their execution to return. Async methods start when first polled.
Protocol-generated task requests use `Response`: observation starts at response
construction, after the raw send, and ends when the caller polls the result or
drops the wrapper. An unpolled wrapper dropped by its caller counts as cancelled.
A completed reply left unpolled is not a caller-observed reply yet. Timed Response
waits retain their existing first-poll timeout behavior. Synchronous protocol
requests are observed by their blocking request; `Response::ready` does not count
that result a second time. Manually constructed ready results are not requests.

`send_request` returns a `ReplyReceiver<R>`; it does not observe how the caller
waits on it, so it is not a caller-observed request. Its deadline clock is
part of the contract: awaited directly, a raw receiver is expired by the
owner's deadline heap on the real clock (the simulated one under
`spawned_sim`), not by a runtime timer, so it does not follow paused Tokio
time; that saves a timer per request on fan-out paths. Wrap it in
`Response::from(rx)`, or use `request`, when a test pauses Tokio time. Such requests
still contribute message, handler, queue and reply-delivery metrics, but only a
framework request/Response wrapper contributes caller-outcome/latency metrics.
Reply delivery means the reply was stored in the request's slot, not proof the
caller consumed it.
Dropping/timing out a caller does not cancel accepted actor work.

### Collection and exporting limits

Collection uses fixed aggregate atomic counters and three fixed 32-bucket
histograms, plus one shared depth counter per live actor/reference set. There is
no global actor registry, label map, per-message metrics allocation, retained
payload/span, callback or exporter queue. Envelopes contain an inline observation
and reuse the actor's shared depth counter. The disabled build has no shared
metrics counter or timing metadata. Internal control messages are not reported
as application traffic.

Call `snapshot` or `render_prometheus` from your own exporter/HTTP task. Export is
pull-based: collection never calls an exporter, performs network I/O or waits for
an exporter lock. Text output has a fixed set of series without actor/message
names, payloads or actor IDs. An application can add bounded, explicit labels
outside the library. Histogram sums saturate at `u64::MAX` nanoseconds; counters
can wrap after `u64::MAX` events. Scrapes are approximate concurrent observations.

There is no built-in HTTP server, OpenTelemetry exporter, causal tracing,
oldest-queued-message age or per-actor histogram in this implementation. These can be evaluated independently of the existing
metrics and without inserting exporter work into handlers.

Use application measurements before choosing a sampling rate; shared atomic
counters themselves can contend under high actor/producer concurrency. The
original [overhead measurements](https://github.com/lambdaclass/spawned/blob/efba24340a01df82f872ec422b9dbaf48f897b04/legacy/research/framework-metrics/2026-11-06/README.md)
are archived.

---

## Testing your actors

The `spawned-test` crate, first published with v0.7.1, is a dev-dependency
for unit-testing actors in both execution modes. It uses only the public
`spawned-concurrency` API. The `tasks` helpers need its default `async`
feature; with `default-features = false` it builds Tokio-free with the
`threads` helpers.

```toml
[dev-dependencies]
spawned-test = "0.9"
```

### Mock a dependency

`Mock` is an actor that implements `Handler<M>` for **every** message type, so
`ActorRef<Mock>` satisfies every `#[protocol]` blanket impl: call protocol
methods on it, or convert it with the generated `to_x_ref()` and hand it to the
code under test. Code that holds a protocol reference (`XRef`) or a
`Recipient<M>` needs no change.

```rust
use spawned_test::tasks::{Mock, Probe};

let rates = Mock::new()
    .on::<rates_protocol::Rate>(|msg| if msg.currency == "EUR" { 110 } else { 100 })
    .spawn();
let out = Probe::<Converted>::new();
let converter = Converter { rates: rates.to_rates_ref(), out: out.recipient() }.spawn();

assert_eq!(converter.convert("EUR".into(), 3).await.unwrap(), Ok(330));
assert_eq!(out.expect(Duration::from_secs(1)).await.cents, 330);
let asked: rates_protocol::Rate = rates.expect(Duration::from_secs(1)).await;
assert_eq!(asked.currency, "EUR");
out.expect_no_message(Duration::from_millis(20)).await;
```

- `on::<M>(|msg: &M| reply)` answers each `M`; the message is still logged.
- `allow_sends()` acknowledges every message whose reply type is `()` without
  a rule; stubbing a wide protocol to observe one method is then a single
  line. A handler cannot tell a send from a request through the public API,
  so this also answers requests returning `Response<()>`; requests with other
  reply types still fail loudly. `allow_send::<M>()` acknowledges one type
  only.
- A message without a rule makes the mock panic with the type name and the
  rule to add. The caller sees `ActorStopped(Panic(..))`; `received()` lists it as
  `Outcome::Unexpected` and `assert_no_unexpected()` fails the test.
- `expect::<M>(timeout)` returns the oldest not-yet-expected `M` (other types
  stay queued); `expect_no_message(window)`, `count::<M>()`, `take_all::<M>()`,
  `received()` and `settle()` (wait until everything sent before is handled;
  5 s bound, `settle_within(d)` to choose it) read the same log.
- A message that gets a reply is logged `Outcome::InFlight` on arrival and
  becomes `Handled` (or `Discarded`) only when the mock's handler returns the
  reply, after its reply closure and any `delay`. The framework sends the
  reply right after; a handler cannot observe that send, so `expect` can
  return a moment before the reply reaches the caller's channel (awaiting the
  caller's request still gets it). `expect_no_message` counts in-flight
  messages; a reply closure that panics logs its message as `Crashed`.
- The log keeps one entry per message for the mock's lifetime, so it suits
  unit tests rather than soak runs with millions of messages.
- Start behaviour (0.9): `on_started(|ctx| Init::error("no backend"))` makes
  the mock's `started()` return that `Init` (continue, error, stop, ignore),
  to test how the code under test handles a dependency that fails to start;
  `start_delay(d)` makes `started()` take `d` first (virtual time under the
  simulator in tasks mode), for `init_timeout` and waiting starts;
  `drop_flag(flag)` sets `flag` when the mock's state is dropped, so a test
  can check that a failed start answered only after the state was gone.

`MockRef` dereferences to `ActorRef<Mock>`. Its own methods win over protocol
methods with the same name; call those through `actor_ref()` or the `XRef`.

A field typed as a concrete `ActorRef<B>` cannot hold a mock: substituting the
handler behind a concrete reference needs a core hook (an envelope downcast)
that phase A does not add. Declare dependencies as protocol references, as
Ethlambda does (`P2PToBlockChainRef`, `RpcToP2PRef`), or as `Recipient<M>`.
Plain trait fakes (`impl RatesProtocol for FixedRates`) still work and need no
runtime; a mock adds the message log, strictness and faults.

### Probe a recipient

`Probe<M>` is a `Recipient<M>` that records what it is sent, without an actor.
`Probe::replying(|msg| reply)` also answers requests; a plain probe logs a
request as unexpected and drops its reply. `close()` makes it behave like a
stopped recipient: once it returns, no further send or request is logged.

There is no actor behind a probe: the reply closure runs on the requester's
thread, inside its request, and a panic in it unwinds into the requester
(the actor under test). Concurrent requests run the closure one at a time,
so keep it short. It may call `close()` or send to the probe; a request to
the same probe from inside its own closure panics instead of deadlocking. A
probe logs a request `Handled` only once the reply is in the requester's
channel.

### Harness helpers

These helpers fail with a report instead of hanging the test:

| Helper | Fails when |
|---|---|
| `settle(&actor, fence, timeout)` | a cheap request does not return, so earlier sends from this caller are not all handled |
| `exit_within(&handle, deadline)` / `join_within(&actor, deadline)` | the actor has not exited, naming it |
| `wait_until(timeout, "what", condition)` | a condition never holds |
| `wait_for_generation(&child, after, deadline)` | a supervised child does not reach a new generation, printing its snapshot |
| `shutdown_supervisor(&supervisor, deadline)` | the supervisor report is incomplete, listing its children |
| `shutdown_system(&system, deadline)` / `TestSystem::shutdown` | the `ActorSystem` report is incomplete, listing unfinished groups, actors, exits and failures |
| `in_actor(&actor, \|state, ctx\| ..)` | the actor is gone or the closure panicked; otherwise runs the closure in one of the actor's turns (after earlier sends) and returns its result, so a test can reach `ctx` (start a job, defer a reply) or inspect state without an ad hoc message or a `cfg(test)` bypass. It runs only after `started()` returned: work in `started()` a test must skip belongs in the constructor or a message |

`TestSystem::new()` owns an `ActorSystem` with a two-worker async group named
`test`, and starts actors and mocks on it. The `threads` module has the
blocking versions of `settle`, `exit_within`, `join_within`, `wait_until` and
`in_actor`.
There is no generic "actor is idle" check: an actor's mailbox can receive from
any sender at any time, so `settle` fences the senders the test controls.
Every async wait in `tasks` (`expect`, `expect_no_message`, `wait_until`,
`exit_within` and the rest) is bounded by the Tokio timer, so the helpers also
work under `#[tokio::test(start_paused = true)]`. Failure messages name the
test line that called the helper (`called at file:line`); the async helpers
capture it when called, since `#[track_caller]` does not reach into an
`async fn`.

### Fault injection

| Fault | How |
|---|---|
| Send an exit signal with a chosen reason | `faults::exit(&handle, reason)` is `ChildHandle::exit(reason)` (see [Exit signals](#exit-signals)): `Normal` is ignored by a non-trapping target; `Kill` ends the target `Killed`, trapping or not; any other reason (`Panic(msg)` included) ends a non-trapping target with exactly that reason, without `stopped()`, and reaches a trapping one as an `Exit`. For an untrappable stop that runs `stopped()`, use `ChildHandle::stop`/`stop_with_reason`. An already-exited target is left alone. Never blocks the caller, even on a `current_thread` runtime. |
| Crash a supervised child and get its replacement | `tasks::restart_child(&child, reason, deadline)`: the returned instance always replaces the one it targeted, even if the child was already restarting; `deadline` bounds the whole call |
| Slow dependency / forced request timeout | `Mock::delay::<M>(d)` with a caller timeout shorter than `d` (`with_request_timeout`, `#[protocol(timeout = ..)]`) |
| Lost message | `Mock::discard::<M>()` (fire-and-forget messages: a request returning `Response<()>` still gets `()`; to lose a request, `delay` it past the caller's timeout) |
| Crashed dependency | `Mock::crash_on::<M>(reason)` |
| Stopped recipient | `Probe::close()` |

Stopping is cooperative: a running handler finishes first, and blocking code is
never preempted. There is no controlled scheduler yet: tests run on the real
Tokio or OS scheduler, so they observe one interleaving per run. Ordering
exploration and replay (roadmap ranks 20-22) come later in the same crate.

The [test kit example](../examples/capabilities/src/bin/test_kit.rs) runs a mock,
a probe and each fault with assertions in both modes.

### Check request histories for linearizability

An actor serialises its requests, so whatever concurrent callers observe must be
explainable by *some* sequential order that respects real time: each request
takes effect at one instant between its call and its reply.
`spawned_test::linearizability` checks a recorded history against a sequential
model you write (Porcupine's algorithm: memoised backtracking, per-key
partitions). It needs no feature and works in both modes.

```rust
use spawned_test::linearizability::{assert_linearizable, partition_by_key, Model, Operation, Recorder};

struct Kv; // Put returns the previous value, Get reads.
impl Model for Kv {
    type State = Option<u64>;
    type Input = KvOp;
    type Output = Option<u64>;
    fn init(&self) -> Option<u64> { None }
    fn step(&self, s: &Option<u64>, op: &KvOp, out: Option<&Option<u64>>) -> Option<Option<u64>> {
        let (next, produced) = match op {
            KvOp::Put(_, v) => (Some(*v), *s),
            KvOp::Get(_) => (*s, *s),
        };
        // `out` is None for a request whose reply never arrived.
        out.is_none_or(|seen| *seen == produced).then_some(next)
    }
    fn partition(&self, h: &[Operation<KvOp, Option<u64>>]) -> Vec<Vec<usize>> {
        partition_by_key(h, |op| op.key()) // keys are independent
    }
}

let recorder = Recorder::new();
// In each client thread or task:
let call = recorder.call(client_id, op);
if let Ok(reply) = actor.request_with_timeout(op, timeout).await {
    call.complete(reply);
} // dropping `call` records it as pending: it may or may not have taken effect
// Afterwards:
assert_linearizable(&Kv, &recorder.take());
```

- A timed-out or cancelled request is *pending*: the checker may place it
  anywhere after its call or leave it out. Record a request whose send was
  rejected as completed with an output your model treats as a no-op.
- The verdict is `Linearizable`, `Illegal` or `Unknown` (the time or state
  budget in `CheckOptions` ran out; never a pass).
- On failure, `Report::explain` prints the longest linearizable prefix per
  partition with the model state after each step, the operation that cannot
  be placed and why each candidate was refused. `Report::to_html` renders a
  Porcupine-style timeline; `assert_linearizable` writes it to
  `$SPAWNED_LINEARIZABILITY_DIR` when set.
- Partition whenever you can: thousands of operations split by key check in
  milliseconds, while a single heavily concurrent partition is exponential in
  the worst case (a corrupted read deep in a 1,000-operation single-key
  history with 16 overlapping clients takes seconds in release builds).

---

## Experimental in 0.8

These items are public and tested but **may change before 1.0** (each is
waiting on a planned design or on a first user). Everything else follows the
release's semver promise.

- The job API (`pipe*`, `reserve_*_job`, `JobOptions`, `JobCtx`), pending the
  compute pool (rank 11b) and helper scopes (rank 15), and the
  `Actor::MAX_NATIVE_JOBS` default (`min(4, available_parallelism)`).
- `PendingReplies` and `Context::deferred_outstanding`.
- `Context::exit_pending` (no OTP counterpart).
- `ChildSpec::max_outstanding` / `max_native_jobs`.
- The registry functions (`register`, `whereis`, `register_owned`, ..), which
  rank 12 moves from process scope to `ActorSystem` scope.
- Helpers: `spawn_helper`, `spawn_blocking_helper`, `ScopedTask`,
  `FactoryContext` (rank 15).
- Placement: `Backend::{Blocking, Thread}`, `pinned_group`, the affinity
  functions, `thread_group_with_helpers`, `async_group_on`.
- The `diagnostics` feature; the `lifecycle-trace` and `failpoints`
  features are test-only.
- `spawned_test::linearizability`.
- `spawned-rt`'s re-exports of Tokio and std types (beyond `run`,
  `block_on`, `ctrl_c`, `time::Instant` and the simulation entry points).

`start_link` and `start_monitor` admit the child to its managed parent's
execution group. A `start_link` child in the parent's system is also owned by
the parent's scope ([Owned children](#owned-children)).

## Further reading

- [Semantics contract](design/semantics.md): every guarantee in one place (ordering, delivery, request outcomes, exit propagation, restarts, shutdown, timers, panics), each linked to what checks it, and what is not guaranteed.
- [Execution groups and supervision design contract](design/execution-groups-supervision.md): the fuller boundaries of the v0.7 APIs.
- [Testing](TESTING.md): scenario tests, failure windows, the TLA+ model and trace validation.
- [Roadmap](../ROADMAP.md): what is planned and why.
- [Archived `legacy/` directory](https://github.com/lambdaclass/spawned/tree/efba24340a01df82f872ec422b9dbaf48f897b04/legacy) (removed; git history at `efba2434`): archived backend research, benchmark reports, reviews and earlier designs.
