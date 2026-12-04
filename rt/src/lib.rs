//! Runtime abstraction layer for `spawned`.
//!
//! This crate wraps tokio and standard library primitives behind a uniform
//! interface. Users typically don't depend on `spawned-rt` types directly —
//! the relevant re-exports (`run`, `CancellationToken`, etc.) are available
//! through `spawned_concurrency::tasks` and `spawned_concurrency::threads`.
//!
//! # Modules
//!
//! - `tasks` — async runtime backed by tokio: `run()`, `spawn()`, `CancellationToken`,
//!   `mpsc`, `oneshot`, `watch`, `timeout`, `sleep`
//! - [`threads`] — blocking runtime using OS threads: `CancellationToken`,
//!   `mpsc`, `oneshot`, `sleep`
#![forbid(unsafe_code)]

#[doc(hidden)]
pub mod ids;
pub mod sync;
#[cfg(feature = "async")]
pub mod tasks;
pub mod threads;
pub mod time;
#[cfg(feature = "fmt-subscriber")]
mod tracing;
