//! Actor framework for Rust, inspired by Erlang/OTP.
//!
//! `spawned-concurrency` provides an actor model where concurrency logic is
//! separated from business logic. Define message interfaces with `#[protocol]`,
//! implement handlers with `#[actor]`, and call methods directly on actor references.
//!
//! # Quick Start
//!
#![cfg_attr(feature = "async", doc = "```")]
#![cfg_attr(not(feature = "async"), doc = "```ignore")]
//! use spawned_concurrency::tasks::{ActorStart as _, Context};
//! use spawned_concurrency::{actor, protocol, Response};
//!
//! #[protocol]
//! pub trait GreeterProtocol: Send + Sync {
//!     fn greet(&self, name: String) -> Response<String>;
//! }
//!
//! pub struct Greeter;
//!
//! #[actor(protocol = GreeterProtocol)]
//! impl Greeter {
//!     #[request_handler]
//!     async fn handle_greet(&mut self, msg: greeter_protocol::Greet, _ctx: &Context<Self>) -> String {
//!         format!("Hello, {}!", msg.name)
//!     }
//! }
//!
//! spawned_rt::tasks::run(async {
//!     // `start` waits for `started()`; `spawn` would not.
//!     let greeter = Greeter.start().await.unwrap();
//!     assert_eq!(greeter.greet("Joe".into()).await.unwrap(), "Hello, Joe!");
//! });
//! ```
//!
//! # Core Concepts
//!
//! **Protocols** — A `#[protocol]` trait defines the message interface. The macro generates:
//! - One message struct per method (in a snake_case submodule)
//! - A type-erased reference type (`XRef = Arc<dyn Protocol>`)
//! - Blanket `impl Protocol for ActorRef<A>` so you can call methods directly
//!
//! Return types determine message kind:
//! - [`Response<T>`] — request, works in both async and sync modes
//! - `Result<(), ActorError>` — fire-and-forget send, returns send result
//! - No return type — fire-and-forget send
//!
//! **Actors** — `#[actor]` on an impl block generates `impl Actor` and `Handler<M>`
//! impls from annotated methods (`#[request_handler]`, `#[send_handler]`, `#[deferred_handler]`).
//! Lifecycle hooks use `#[started]` and `#[stopped]`.
//!
//! **Type-Erased References** — Each protocol generates an `XRef` type alias
//! (e.g., `NameServerRef = Arc<dyn NameServerProtocol>`) and a `ToXRef` converter
//! trait. This lets actors accept protocol references without knowing the concrete
//! actor type — useful for cross-actor communication patterns.
//!
//! # Modules
//!
//! - `tasks` — async actor runtime (default `async` feature; requires Tokio)
//! - [`threads`] — blocking actor runtime (native OS threads)
//! - [`registry`] — global name-based actor registry
//! - [`response`] — `Response<T>` unified wrapper for request-response
//! - [`error`] — `ActorError` and `ExitReason` types
//! - [`message`] — `Message` trait for defining message types
//! - [`child_handle`] — `ChildHandle` and `ActorId` for type-erased actor management
//! - [`monitor`] — `MonitorRef` and `Down` for unidirectional death observation
//! - [`link`] — `Exit` and bidirectional links with `trap_exit` semantics
//!
//! # Choosing `tasks` vs `threads`
//!
//! Both modules provide identical `Actor`, `Handler<M>`, `ActorRef<A>`, and
//! `Context<A>` types. Use `tasks` when you need async I/O or high actor counts.
//! Use `threads` for CPU-bound work or when you want to avoid an async runtime.
//! Switching requires changing imports and adding/removing `async`/`.await`.
//!
//! # Advanced
//!
//! - [`message::Message`] trait for manual message definitions without `#[protocol]`
//! - `Recipient<M>` (`Arc<dyn Receiver<M>>`) for type-erased per-message references
//! - `tasks::Backend` enum for choosing async runtime, blocking pool, or OS thread
#![forbid(unsafe_code)]

#[cfg(test)]
mod test_wait;

#[cfg(test)]
#[path = "../tests/support/drop_subprocess.rs"]
mod drop_subprocess;

// Must precede the modules that place `fail_point!` sites.
#[macro_use]
mod failpoint_macro;
#[cfg(feature = "failpoints")]
pub mod failpoints;

pub mod child_handle;
pub mod error;
pub mod introspection;
// Test-only: public (and unstable) with the `lifecycle-trace` feature.
#[cfg(feature = "lifecycle-trace")]
pub mod lifecycle_trace;
#[cfg(not(feature = "lifecycle-trace"))]
#[allow(dead_code)]
pub(crate) mod lifecycle_trace;
pub mod link;
pub mod message;
pub mod monitor;
pub mod registry;
// Reached through the crate root, `tasks` and `threads`; the module path
// is not part of the API.
#[doc(hidden)]
pub mod reply;
pub mod response;
mod start;
#[cfg(feature = "async")]
mod stop_token;
#[cfg(feature = "async")]
pub mod supervision;
#[cfg(feature = "async")]
pub mod system;
#[cfg(feature = "async")]
pub mod tasks;
pub mod threads;

pub use child_handle::{ActorId, ChildHandle};
pub use error::{ActorError, ExitReason, NoProc};
pub use link::Exit;
pub use monitor::{Down, MonitorRef};
pub use reply::{
    Deadline, DeferError, Delivery, InsertError, InsertErrorKind, PendingReplies, PendingReply,
    ReplyReceiver, ReplyTo,
};
pub use response::{Response, DEFAULT_REQUEST_TIMEOUT};
pub use start::{StartError, StartOutcome, Timeout};
// send_handler also supports manual Handler impls. request_handler and
// deferred_handler are method markers consumed by #[actor], not standalone
// proc macros to re-export.
pub use spawned_macros::{actor, protocol, send_handler};
/// The instant type of reply and job deadlines (`Deadline::At`,
/// `JobOptions::deadline`, `ReplyTo::deadline`, `JobCtx::emit_at`):
/// `std::time::Instant`, or the simulated clock's instant under
/// `--cfg spawned_sim`. Re-exported so callers need not depend on
/// `spawned-rt`.
pub use spawned_rt::time::Instant;

/// Seeded async test attribute: `#[spawned_concurrency::sim_test]`.
///
/// Runs the test once on Tokio in normal builds, and over a range of seeds on
/// the deterministic simulator (one thread, seeded scheduling, virtual time)
/// under `RUSTFLAGS="--cfg spawned_sim --cfg tokio_unstable"` (in this
/// repository, `cargo sim-test`). The expansion goes through this crate
/// (`spawned_concurrency::__private`), so no direct `spawned-rt` dependency
/// is needed; a crate that renames `spawned-concurrency` passes
/// `crate = my_spawned`. `#[sim_test(sim_only)]` compiles the test only
/// under the simulator, without `#[cfg(spawned_sim)]` or `unexpected_cfgs`
/// configuration in the calling crate. Failing seeds print
/// `SPAWNED_SIM_SEED` and `SPAWNED_SIM_TAPE` replay commands. See
/// `docs/TESTING.md`, "Seeds and decision tapes under `--cfg spawned_sim`",
/// for the options, replay and what the simulator does not model.
pub use spawned_macros::sim_test;

#[cfg(feature = "async")]
pub use spawned_rt::tasks::sometimes;

// `#[sim_test(sim_only)]`: the cfg is evaluated here, in a crate that
// declares it, so callers need no `unexpected_cfgs` configuration.
#[cfg(spawned_sim)]
#[doc(hidden)]
#[macro_export]
macro_rules! __sim_only {
    ($($item:item)*) => { $($item)* };
}
#[cfg(not(spawned_sim))]
#[doc(hidden)]
#[macro_export]
macro_rules! __sim_only {
    ($($item:item)*) => {};
}

#[cfg(all(kani, feature = "async"))]
mod kani_proofs;
#[cfg(all(test, feature = "async"))]
mod link_regression_tests;
#[cfg(test)]
mod native_link_regression_tests;

mod actor_cleanup;
mod mailbox;

/// Hooks for `spawned-test` and macro-generated code. Not part of the public
/// API: no semver promise, may change in any release.
#[doc(hidden)]
pub mod __private {
    use crate::reply::{Deadline, PendingReply, ReplyReceiver};
    use crate::ActorError;

    /// `#[sim_test]` expands through this, so a test crate needs no direct
    /// `spawned-rt` dependency.
    #[cfg(feature = "async")]
    pub use spawned_rt::tasks::SimTest;

    /// `#[sim_test(sim_only)]`: keeps its items only under `spawned_sim`.
    pub use crate::__sim_only as sim_only;

    /// Seals `Receiver` (tasks and threads): implemented by
    /// `ActorRef`, `Context` and spawned-test's probe only.
    pub trait Sealed {}

    /// A `PendingReply` not tied to an actor turn, and its receiver
    /// (`spawned_test::reply_pair`).
    pub fn reply_pair<R: Send + 'static>(
        deadline: Deadline,
    ) -> (PendingReply<'static, R>, ReplyReceiver<R>) {
        crate::reply::reply_pair(deadline)
    }

    /// The `PendingReply` of a sent message (`spawned_test::detached_reply`).
    pub fn detached_reply<R: Send + 'static>() -> PendingReply<'static, R> {
        PendingReply::detached()
    }

    /// Answer `ActorStopped` (a test double standing in for an absent actor).
    pub fn discharge_stopped<R: Send + 'static>(reply: PendingReply<'_, R>) {
        reply.discharge_stopped()
    }

    /// Run `f` in one of the actor's turns (`spawned_test::tasks::in_actor`).
    #[cfg(feature = "async")]
    pub fn in_turn<A, R, F>(
        actor: &crate::tasks::ActorRef<A>,
        f: F,
    ) -> Result<ReplyReceiver<R>, ActorError>
    where
        A: crate::tasks::Actor,
        R: Send + 'static,
        F: FnOnce(&mut A, &crate::tasks::Context<A>) -> R + Send + 'static,
    {
        actor.in_turn(f)
    }

    /// Run `f` in one of the actor's turns (`spawned_test::threads::in_actor`).
    pub fn in_turn_threads<A, R, F>(
        actor: &crate::threads::ActorRef<A>,
        f: F,
    ) -> Result<ReplyReceiver<R>, ActorError>
    where
        A: crate::threads::Actor,
        R: Send + 'static,
        F: FnOnce(&mut A, &crate::threads::Context<A>) -> R + Send + 'static,
    {
        actor.in_turn(f)
    }
}

mod instrumentation;
#[cfg(feature = "metrics")]
pub mod metrics;

// Resolve feature gating in the defining crate, not in a protocol consumer's
// unrelated feature namespace. Proc macros use this for their async blanket impl.
#[doc(hidden)]
#[macro_export]
#[cfg(feature = "async")]
macro_rules! __spawned_async_items { ($($item:item)*) => { $($item)* }; }
#[doc(hidden)]
#[macro_export]
#[cfg(not(feature = "async"))]
macro_rules! __spawned_async_items {
    ($($item:item)*) => {};
}

/// The crate README's example, compiled and run as a doctest so the
/// crates.io landing page cannot drift from the API.
#[cfg(all(doctest, feature = "async"))]
#[doc = include_str!("../README.md")]
pub struct ReadmeDoctest;
