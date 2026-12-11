//! Owned execution groups and lifecycle-owned helper scopes.
//!
//! Ordinary `.spawn()` remains ambient and unmanaged. Explicit group admission
//! owns actors/helpers and keeps their runtime alive until managed cleanup ends.
use crate::stop_token::StopToken;
use crate::{child_handle::ChildHandle, error::ExitReason, link};
use futures::{
    future::{select, BoxFuture, Either},
    FutureExt,
};
use spawned_rt::tasks::{self as rt, watch, CancellationToken, Handle, JoinHandle};
use std::{
    collections::BTreeMap,
    future::Future,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, OnceLock, Weak,
    },
    time::Duration,
};
// Virtual time under `--cfg spawned_sim`; `std::time::Instant` otherwise.
use spawned_rt::time::Instant;
mod group;
use group::GroupInner;
mod sync {
    pub(crate) use std::sync::{Arc, Mutex, MutexGuard};
}
mod admission;
pub(crate) use admission::Admission;
use admission::{Admits, GroupRef, Reserve};

/// Resource models are opt-in; thread pools reserve one native thread per live
/// actor, while pinned shards multiplex actors cooperatively on fixed CPUs.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExecutionProfile {
    AsyncPool {
        workers: usize,
    },
    ThreadPool {
        workers: usize,
        helper_workers: usize,
    },
    PinnedShards {
        cpus: Vec<usize>,
    },
}
impl ExecutionProfile {
    fn validate(&self) -> Result<(), SystemError> {
        if !(1..=1024).contains(&self.workers())
            || matches!(self, Self::ThreadPool { helper_workers, .. } if !(1..=1024).contains(helper_workers))
        {
            return Err(SystemError::InvalidWorkerBudget);
        }
        if let Self::PinnedShards { cpus } = self {
            let allowed =
                rt::affinity::available_cpus().map_err(|e| SystemError::Affinity(e.to_string()))?;
            let mut seen = std::collections::BTreeSet::new();
            if cpus
                .iter()
                .any(|cpu| !allowed.contains(cpu) || !seen.insert(*cpu))
            {
                return Err(SystemError::Affinity(
                    "CPUs must be unique members of the caller's allowed affinity mask".into(),
                ));
            }
        }
        Ok(())
    }
    fn workers(&self) -> usize {
        match self {
            Self::AsyncPool { workers } | Self::ThreadPool { workers, .. } => *workers,
            Self::PinnedShards { cpus } => cpus.len(),
        }
    }
}

static NEXT_ADMISSION: AtomicU64 = AtomicU64::new(1);
/// Per world under the simulator (D5), where 2^64 admissions cannot happen.
#[cfg(all(spawned_sim, feature = "async"))]
fn next_admission() -> Result<u64, SystemError> {
    Ok(spawned_rt::ids::next(&NEXT_ADMISSION))
}
#[cfg(not(all(spawned_sim, feature = "async")))]
fn next_admission() -> Result<u64, SystemError> {
    let mut current = NEXT_ADMISSION.load(Ordering::Relaxed);
    loop {
        let next = current.checked_add(1).ok_or(SystemError::Closed)?;
        match NEXT_ADMISSION.compare_exchange_weak(
            current,
            next,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return Ok(current),
            Err(observed) => current = observed,
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum SystemError {
    #[error("no free persistent actor thread; stop/join a scope before admission")]
    Capacity,
    #[error("invalid shard index or profile without explicit shards")]
    InvalidShard,
    #[error("CPU affinity configuration failed: {0}")]
    Affinity(String),
    #[error("system, group or actor scope is closed")]
    Closed,
    #[error("name must be nonempty and contain no NUL bytes")]
    InvalidName,
    #[error("worker budget must be between 1 and 1024")]
    InvalidWorkerBudget,
    #[error("name already exists: {0}")]
    DuplicateName(String),
    #[error("runtime construction failed: {0}")]
    Runtime(String),
    #[error("execution group belongs to a different actor system")]
    ForeignGroup,
    #[error("this actor has no managed helper scope; start it in a group")]
    UnmanagedActor,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum HelperError {
    #[error("owned helper was cancelled before completion")]
    Cancelled,
    #[error("owned helper panicked: {0}")]
    Panicked(String),
}

/// A registered helper's join handle. Dropping it does not detach ownership:
/// its scope still cancels and joins the helper before cleanup completes.
pub struct ScopedTask<T>(JoinHandle<Result<T, HelperError>>);
impl<T> ScopedTask<T> {
    pub async fn join(self) -> Result<T, HelperError> {
        match self.0.await {
            Ok(result) => result,
            Err(error) if error.is_cancelled() => Err(HelperError::Cancelled),
            Err(error) => Err(HelperError::Panicked(error.to_string())),
        }
    }
    pub fn abort(&self) {
        self.0.abort();
    }
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub(crate) struct Control {
    pub(crate) handle: Handle,
    close: CancellationToken,
    done: watch::Receiver<bool>,
}
impl Control {
    /// Simulation: the control "runtime" is the thread's simulated executor;
    /// `done` is published by a simulated task once the system closes.
    #[cfg(spawned_sim)]
    fn new() -> Result<Self, SystemError> {
        let close = CancellationToken::new();
        let closing = close.clone();
        let (done_tx, done) = watch::channel(false);
        let handle = rt::sim::ambient_handle();
        drop(handle.spawn(async move {
            closing.cancelled().await;
            done_tx.send_replace(true);
        }));
        Ok(Self {
            handle,
            close,
            done,
        })
    }
    #[cfg(not(spawned_sim))]
    fn new() -> Result<Self, SystemError> {
        let close = CancellationToken::new();
        let closing = close.clone();
        let (done_tx, done) = watch::channel(false);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("spawned-control".into())
            .spawn(move || {
                let built = std::panic::catch_unwind(rt::control_runtime);
                match built {
                    Ok(Ok(runtime)) => {
                        if tx.send(Ok(runtime.handle().clone())).is_ok() {
                            runtime.block_on(closing.cancelled());
                        }
                        drop(runtime);
                    }
                    Ok(Err(e)) => {
                        let _ = tx.send(Err(e.to_string()));
                    }
                    Err(_) => {
                        let _ = tx.send(Err("control runtime panicked".into()));
                    }
                }
                done_tx.send_replace(true);
            })
            .map_err(|e| SystemError::Runtime(e.to_string()))?;
        let handle = rx
            .recv()
            .map_err(|e| SystemError::Runtime(e.to_string()))?
            .map_err(SystemError::Runtime)?;
        Ok(Self {
            handle,
            close,
            done,
        })
    }
}
impl Drop for Control {
    fn drop(&mut self) {
        self.close.cancel();
    }
}

pub(crate) trait ShutdownUnit: Send + Sync {
    fn close_admission(&self);
    fn stop(&self);
    fn stop_remaining(&self);
    fn joined(&self) -> BoxFuture<'_, ()>;
    fn is_done(&self) -> bool;
    fn failure(&self) -> Option<String>;
    /// The unit's supervision tree, for snapshots (a root supervisor).
    fn tree(&self) -> Option<crate::supervision::SupervisorTree> {
        None
    }
}

#[derive(Clone)]
struct ShutdownUnitEntry {
    id: u64,
    unit: Arc<dyn ShutdownUnit>,
}
enum ShutdownTarget {
    Unit(ShutdownUnitEntry),
    Scope(Arc<Scope>),
}
impl ShutdownTarget {
    fn id(&self) -> u64 {
        match self {
            Self::Unit(entry) => entry.id,
            Self::Scope(scope) => scope.id,
        }
    }
}
struct SystemState {
    closing: bool,
    groups: Vec<Arc<GroupInner>>,
    units: Vec<ShutdownUnitEntry>,
    shutdown_scopes: Vec<Arc<Scope>>,
    coordinator_failures: Vec<String>,
}
pub(crate) struct SystemInner {
    id: crate::introspection::SystemId,
    state: Mutex<SystemState>,
    pub(crate) control: Control,
    /// Coordinator trace id (`lifecycle-trace`; zero-sized otherwise).
    trace: crate::lifecycle_trace::TraceId,
    /// Entry in the process-wide system table (`console`), removed when
    /// this state is dropped (after shutdown completes).
    #[cfg(any(feature = "console", feature = "introspection"))]
    listed: crate::introspection::table::systems::ListedSystem,
}

/// Owns runtime groups and managed lifecycle trees. Drop requests shutdown;
/// explicitly await shutdown to observe cleanup and unfinished work.
pub struct ActorSystem {
    pub(crate) inner: Arc<SystemInner>,
}
impl ActorSystem {
    pub fn new() -> Result<Self, SystemError> {
        let id = crate::introspection::SystemId::next();
        let system = Self {
            inner: Arc::new(SystemInner {
                id,
                state: Mutex::new(SystemState {
                    closing: false,
                    groups: Vec::new(),
                    units: Vec::new(),
                    shutdown_scopes: Vec::new(),
                    coordinator_failures: Vec::new(),
                }),
                control: Control::new()?,
                trace: crate::lifecycle_trace::TraceId::next(),
                #[cfg(any(feature = "console", feature = "introspection"))]
                listed: crate::introspection::table::systems::ListedSystem::new(id),
            }),
        };
        #[cfg(any(feature = "console", feature = "introspection"))]
        system.inner.listed.publish(&system.inner);
        Ok(system)
    }

    /// This system's identity, unique in the process
    /// ([`ActorInfo::system`](crate::introspection::ActorInfo::system)).
    pub fn id(&self) -> crate::introspection::SystemId {
        self.inner.id
    }

    /// Every actor of this system's groups not yet published, in id order
    /// (tier 0: read from the groups' scopes, out of band). An actor between
    /// its death point and publication reads `Dead { published: false }`.
    pub fn actors(&self) -> Vec<crate::introspection::ActorInfo> {
        let mut actors: Vec<_> = self
            .inner
            .groups()
            .iter()
            .flat_map(|group| group.actors())
            .collect();
        actors.sort_by_key(|info| info.id);
        actors
    }

    /// This system's groups, their actors and its root supervision trees
    /// (tier 0, out of band; not one instant). See
    /// [`SystemSnapshot`](crate::introspection::SystemSnapshot).
    pub fn snapshot(&self) -> crate::introspection::SystemSnapshot {
        self.inner.snapshot()
    }

    /// Lifecycle trace id of this system's shutdown coordinator
    /// (`lifecycle_trace::take`).
    #[cfg(feature = "lifecycle-trace")]
    #[doc(hidden)]
    pub fn trace_id(&self) -> u64 {
        self.inner.trace.0
    }

    /// Construct a parked pool with an explicit async worker budget. Construction
    /// is synchronous/fallible; call it during application setup.
    pub fn async_group(
        &self,
        name: impl Into<String>,
        workers: usize,
    ) -> Result<ExecutionGroup, SystemError> {
        self.add_group(name.into(), ExecutionProfile::AsyncPool { workers })
    }
    /// Admit managed actors on an existing runtime, without creating or owning
    /// its worker pool. The caller must keep that runtime alive and driven until
    /// system shutdown completes. Shutdown joins managed roots/helpers, but does
    /// not stop the shared runtime or ambient tasks started outside the group.
    /// The reported worker count describes the shared pool, not reserved capacity.
    pub fn async_group_on(
        &self,
        name: impl Into<String>,
        runtime: &Handle,
    ) -> Result<ExecutionGroup, SystemError> {
        self.add_group_with_runtime(
            name.into(),
            ExecutionProfile::AsyncPool {
                workers: runtime.metrics().num_workers(),
            },
            Some(runtime.clone()),
        )
    }

    /// Fixed native actor roots sharing a sized async helper runtime. Each live
    /// scope reserves a worker even while idle; full admission returns Capacity.
    pub fn thread_group(
        &self,
        name: impl Into<String>,
        workers: usize,
    ) -> Result<ExecutionGroup, SystemError> {
        self.thread_group_with_helpers(name, workers, 1)
    }
    /// Fixed native actor roots with an explicit async helper-worker budget.
    /// Both worker budgets must be between 1 and 1024.
    pub fn thread_group_with_helpers(
        &self,
        name: impl Into<String>,
        workers: usize,
        helper_workers: usize,
    ) -> Result<ExecutionGroup, SystemError> {
        self.add_group(
            name.into(),
            ExecutionProfile::ThreadPool {
                workers,
                helper_workers,
            },
        )
    }
    /// Parked single-thread runtime shards, pinned to explicit allowed Linux CPUs.
    /// Use group.shard(i) to retain pipeline placement across actor generations.
    pub fn pinned_group(
        &self,
        name: impl Into<String>,
        cpus: Vec<usize>,
    ) -> Result<ExecutionGroup, SystemError> {
        self.add_group(name.into(), ExecutionProfile::PinnedShards { cpus })
    }
    fn add_group(
        &self,
        name: String,
        profile: ExecutionProfile,
    ) -> Result<ExecutionGroup, SystemError> {
        self.add_group_with_runtime(name, profile, None)
    }
    fn add_group_with_runtime(
        &self,
        name: String,
        profile: ExecutionProfile,
        runtime: Option<Handle>,
    ) -> Result<ExecutionGroup, SystemError> {
        if name.is_empty() || name.contains('\0') {
            return Err(SystemError::InvalidName);
        }
        profile.validate()?;
        let mut system = lock(&self.inner.state);
        if system.closing {
            return Err(SystemError::Closed);
        }
        if system.groups.iter().any(|g| g.name == name) {
            return Err(SystemError::DuplicateName(name));
        }
        let group = GroupInner::new(self.inner.id, name, profile, runtime)?;
        let result = ExecutionGroup {
            inner: Arc::downgrade(&group),
            selection: None,
        };
        system.groups.push(group);
        Ok(result)
    }

    /// Close admission and request ordered shutdown. At expiry the report owns
    /// pending shutdown state, which can be awaited again. Blocking Rust is not
    /// forcibly killed and runtime destruction never blocks this caller thread.
    pub async fn shutdown(&self, grace: Duration) -> ShutdownReport {
        self.inner.begin_shutdown(grace);
        ShutdownReport {
            pending: Some(self.inner.clone()),
            complete: false,
            unfinished_groups: Vec::new(),
            unfinished_actors: Vec::new(),
            unfinished_actor_details: Vec::new(),
            exits: Vec::new(),
            supervisor_failures: Vec::new(),
            group_failures: Vec::new(),
            coordinator_failures: Vec::new(),
            unfinished_jobs: Vec::new(),
        }
        .wait(grace)
        .await
    }

    pub fn supervisor(
        &self,
        config: crate::supervision::SupervisorConfig,
    ) -> Result<crate::supervision::SupervisorBuilder, crate::supervision::SupervisorError> {
        crate::supervision::SupervisorBuilder::new(self, config)
    }
}
impl Drop for ActorSystem {
    fn drop(&mut self) {
        self.inner.begin_shutdown(Duration::from_secs(5));
    }
}

impl SystemInner {
    pub(crate) fn id(&self) -> crate::introspection::SystemId {
        self.id
    }
    fn groups(&self) -> Vec<Arc<GroupInner>> {
        lock(&self.state).groups.clone()
    }
    /// The async runtimes of this system's async and pinned groups for the
    /// watchdog's starvation probes: `(group, shard, runtime)`, with `shard`
    /// `None` for a one-runtime group. Groups whose runtime teardown has
    /// completed (retired by a finished shutdown) are left out; groups still
    /// draining are kept. `None` when the system's state is locked (the
    /// watchdog never waits).
    #[cfg(all(feature = "introspection", not(spawned_sim)))]
    pub(crate) fn try_async_runtimes(&self) -> Option<Vec<(String, Option<usize>, Handle)>> {
        let groups = match self.state.try_lock() {
            Ok(state) => state.groups.clone(),
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner().groups.clone(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        let mut runtimes = Vec::new();
        for group in groups {
            if matches!(group.profile, ExecutionProfile::ThreadPool { .. }) || *group.done.borrow()
            {
                continue;
            }
            let shards = group.shard_count();
            for target in 0..shards {
                let shard = (shards > 1).then_some(target);
                runtimes.push((group.name.clone(), shard, group.handle(target)));
            }
        }
        Some(runtimes)
    }
    /// Groups, then root supervisors, each read with no system lock held.
    pub(crate) fn snapshot(&self) -> crate::introspection::SystemSnapshot {
        let (groups, units) = {
            let state = lock(&self.state);
            (state.groups.clone(), state.units.clone())
        };
        crate::introspection::SystemSnapshot {
            id: self.id,
            groups: groups.iter().map(|group| group.snapshot()).collect(),
            supervisors: units
                .iter()
                .filter(|entry| !entry.unit.is_done())
                .filter_map(|entry| entry.unit.tree())
                .collect(),
        }
    }
    pub(crate) fn accepts_group(&self, group: &ExecutionGroup) -> Result<(), SystemError> {
        let state = lock(&self.state);
        if state.closing {
            return Err(SystemError::Closed);
        }
        let group = group.inner.upgrade().ok_or(SystemError::Closed)?;
        if state.groups.iter().any(|owned| Arc::ptr_eq(owned, &group)) {
            Ok(())
        } else {
            Err(SystemError::ForeignGroup)
        }
    }
    pub(crate) fn register_unit(&self, unit: Arc<dyn ShutdownUnit>) -> Result<(), SystemError> {
        let mut state = lock(&self.state);
        if state.closing {
            return Err(SystemError::Closed);
        }
        state.units.retain(|entry| !entry.unit.is_done());
        state.units.push(ShutdownUnitEntry {
            id: next_admission()?,
            unit,
        });
        Ok(())
    }
    fn begin_shutdown(self: &Arc<Self>, grace: Duration) {
        let began = Instant::now();
        let (groups, units, scopes) = {
            // Keep initialization serialized with repeated shutdown calls so
            // even a zero-time report sees the admitted-scope snapshot.
            let mut state = lock(&self.state);
            if state.closing {
                return;
            }
            state.closing = true;
            let groups = state.groups.clone();
            let units = state.units.clone();
            for entry in &units {
                entry.unit.close_admission();
            }
            for group in &groups {
                group.close_admission();
            }
            let mut scopes: Vec<_> = groups
                .iter()
                .flat_map(|g| lock(&g.state).scopes.values().cloned().collect::<Vec<_>>())
                .collect();
            scopes.sort_by_key(|s| s.id);
            state.shutdown_scopes = scopes.clone();
            (groups, units, scopes)
        };
        let control_close = self.control.close.clone();
        // The coordinator holds ownership while cleanup is pending. Logical
        // group/actor handles never own this runtime or this system.
        let owner = self.clone();
        let mut targets: Vec<_> = units.iter().cloned().map(ShutdownTarget::Unit).collect();
        targets.extend(
            scopes
                .iter()
                .filter(|scope| scope.parent.is_none())
                .cloned()
                .map(ShutdownTarget::Scope),
        );
        targets.sort_by_key(ShutdownTarget::id);
        let trace = crate::lifecycle_trace::Coordinator::begin(
            self.trace,
            targets.iter().rev().map(ShutdownTarget::id),
        );
        self.control.handle.spawn(async move {
            let ordered = std::panic::AssertUnwindSafe(async {
                // Keep reverse admission order across standalone actors and trees.
                // At the initial shutdown deadline, signal remaining targets rather
                // than leaving earlier dependencies running behind stuck cleanup.
                for target in targets.iter().rev() {
                    fail_point!("system.shutdown_before_target", async);
                    let remaining = grace.saturating_sub(began.elapsed());
                    match target {
                        ShutdownTarget::Unit(entry) => {
                            entry.unit.stop();
                            trace.stop_next(entry.id);
                            let joined = rt::timeout(remaining, entry.unit.joined()).await.is_ok();
                            trace.joined(entry.id, joined);
                            if !joined {
                                entry.unit.stop_remaining();
                            }
                        }
                        ShutdownTarget::Scope(scope) => {
                            // The system is a standalone actor's parent: its
                            // Shutdown is a parent exit signal (E3).
                            scope.set_cleanup_timeout(remaining);
                            scope.signal_parent(ExitReason::Shutdown(None));
                            trace.stop_next(scope.id);
                            let joined = rt::timeout(remaining, scope.joined()).await.is_ok();
                            trace.joined(scope.id, joined);
                        }
                    }
                }
                // The ordered pass ended: every target joined, or the grace
                // expired. At grace expiry every remaining actor gets the kill
                // (E3), so no nested child remains unsignalled behind a stuck
                // sibling's longer per-child cleanup timeout. Before it, the
                // remaining scopes only get the parent's Shutdown (a no-op for
                // actors already past their death point).
                let expired = began.elapsed() >= grace;
                for scope in scopes.iter().rev() {
                    if expired {
                        scope.kill();
                    } else {
                        scope.signal_parent(ExitReason::Shutdown(None));
                    }
                }
                trace.ordered_end(expired);
                // Runtime teardown still requires actual completion, independently
                // of the ordering grace and the caller's report timeout.
                for entry in &units {
                    entry.unit.joined().await;
                    trace.finish(entry.id);
                }
                for scope in &scopes {
                    scope.joined().await;
                    trace.finish(scope.id);
                }
                for group in groups.iter().rev() {
                    wait_true(group.done.clone()).await;
                }
            })
            .catch_unwind()
            .await;
            if let Err(payload) = ordered {
                let message = crate::error::panic_message(&*payload);
                crate::mailbox::dispose_panic(payload);
                owner.record_coordinator_failure(format!(
                    "system shutdown coordinator panicked: {message}"
                ));
                trace.crash(|| !lock(&owner.state).coordinator_failures.is_empty());
                owner
                    .emergency_shutdown(&groups, &units, &scopes, &trace)
                    .await;
            }
            trace.join();
            drop(owner);
            control_close.cancel();
        });
    }
    fn record_coordinator_failure(&self, message: String) {
        let mut state = lock(&self.state);
        if state.coordinator_failures.len() < 16 && !state.coordinator_failures.contains(&message) {
            state.coordinator_failures.push(message);
        }
    }
    async fn emergency_shutdown(
        &self,
        groups: &[Arc<GroupInner>],
        units: &[ShutdownUnitEntry],
        scopes: &[Arc<Scope>],
        trace: &crate::lifecycle_trace::Coordinator,
    ) {
        loop {
            let result = std::panic::AssertUnwindSafe(async {
                let mut signalled = true;
                for entry in units.iter().rev() {
                    if entry.unit.is_done() {
                        continue;
                    }
                    if let Err(payload) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            entry.unit.stop_remaining()
                        }))
                    {
                        let message = crate::error::panic_message(&*payload);
                        crate::mailbox::dispose_panic(payload);
                        self.record_coordinator_failure(format!(
                            "emergency supervisor stop panicked: {message}"
                        ));
                        signalled = false;
                    }
                }
                for scope in scopes.iter().rev() {
                    if let Err(payload) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            scope.stop(ExitReason::Shutdown(None))
                        }))
                    {
                        let message = crate::error::panic_message(&*payload);
                        crate::mailbox::dispose_panic(payload);
                        self.record_coordinator_failure(format!(
                            "emergency actor stop panicked: {message}"
                        ));
                        signalled = false;
                    }
                }
                trace.emergency_signalled(signalled);
                for entry in units {
                    if rt::timeout(Duration::from_millis(10), entry.unit.joined())
                        .await
                        .is_err()
                    {
                        signalled = false;
                    } else {
                        trace.finish(entry.id);
                    }
                }
                for scope in scopes {
                    if rt::timeout(Duration::from_millis(10), scope.joined())
                        .await
                        .is_err()
                    {
                        signalled = false;
                    } else {
                        trace.finish(scope.id);
                    }
                }
                if !signalled {
                    return false;
                }
                for group in groups.iter().rev() {
                    wait_true(group.done.clone()).await;
                }
                true
            })
            .catch_unwind()
            .await;
            match result {
                Ok(true) => return,
                Ok(false) => (),
                Err(payload) => {
                    let message = crate::error::panic_message(&*payload);
                    crate::mailbox::dispose_panic(payload);
                    self.record_coordinator_failure(format!("emergency join panicked: {message}"));
                }
            }
            // Keep ownership and a visible failure if an internal stop keeps
            // failing. Reports remain incomplete; retry without a busy loop.
            rt::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// Incomplete shutdown retains ownership, not permission to admit more work.
pub struct ShutdownReport {
    pending: Option<Arc<SystemInner>>,
    pub complete: bool,
    pub unfinished_groups: Vec<String>,
    /// Unfinished actor scopes, including registered helpers after actor exit.
    /// An ID may also appear in exits when only its helper cleanup remains.
    pub unfinished_actors: Vec<crate::ActorId>,
    /// Named/type diagnostics for the same unfinished scopes. Message type and
    /// turn age require the opt-in `introspection` feature; no payloads are retained.
    pub unfinished_actor_details: Vec<ActorDiagnostic>,
    pub exits: Vec<ActorExit>,
    pub supervisor_failures: Vec<String>,
    pub group_failures: Vec<String>,
    /// Coordinator panics recovered through emergency stop-and-join.
    pub coordinator_failures: Vec<String>,
    /// Dead actors whose job cleanup is incomplete: `(actor, running jobs)`
    /// still executing after the cleanup deadline (deferred-replies §5).
    pub unfinished_jobs: Vec<(crate::ActorId, usize)>,
}
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ActorExit {
    pub id: crate::ActorId,
    pub reason: ExitReason,
}
/// A point-in-time view; the actor may finish immediately after the snapshot.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ActorDiagnostic {
    pub id: crate::ActorId,
    /// ChildSpec name, or the first successful managed registration name.
    pub name: Option<String>,
    pub actor_type: &'static str,
    /// Active envelope type, absent when idle, in lifecycle hooks or status
    /// turns, or without the `introspection` feature. Payloads are never
    /// inspected.
    pub message_type: Option<&'static str>,
    pub turn_age: Option<Duration>,
}
impl ShutdownReport {
    pub async fn wait(mut self, grace: Duration) -> Self {
        let Some(owner) = self.pending.as_ref() else {
            return self;
        };
        self.complete = rt::timeout(grace, wait_true(owner.control.done.clone()))
            .await
            .unwrap_or(false);
        let state = lock(&owner.state);
        self.coordinator_failures = state.coordinator_failures.clone();
        self.unfinished_groups = state
            .groups
            .iter()
            .filter(|g| !*g.done.borrow())
            .map(|g| g.name.clone())
            .collect();
        self.unfinished_actor_details = state
            .shutdown_scopes
            .iter()
            .filter(|s| !*s.done.borrow())
            .filter_map(|s| s.diagnostic())
            .collect();
        self.unfinished_actors = self.unfinished_actor_details.iter().map(|d| d.id).collect();
        self.unfinished_jobs = state
            .shutdown_scopes
            .iter()
            .filter_map(|s| {
                let running = s.unfinished_jobs();
                (running > 0).then(|| s.child().map(|c| (c.id(), running)))?
            })
            .collect();
        self.exits = state
            .shutdown_scopes
            .iter()
            .filter_map(|s| {
                let child = s.child()?;
                Some(ActorExit {
                    id: child.id(),
                    reason: child.exit_reason()?,
                })
            })
            .collect();
        self.supervisor_failures = state
            .units
            .iter()
            .filter_map(|entry| entry.unit.failure())
            .collect();
        self.group_failures = state
            .groups
            .iter()
            .flat_map(|group| {
                lock(&group.failures)
                    .iter()
                    .map(|error| format!("{}: {error}", group.name))
                    .collect::<Vec<_>>()
            })
            .collect();
        self.complete &= self.unfinished_groups.is_empty();
        drop(state);
        if self.complete {
            self.pending = None;
        }
        self
    }
}

pub(crate) async fn wait_true(mut rx: watch::Receiver<bool>) -> bool {
    loop {
        if *rx.borrow_and_update() {
            return true;
        }
        if rx.changed().await.is_err() {
            return false;
        }
    }
}

pub(crate) struct GroupState {
    closing: bool,
    retiring: bool,
    scopes: BTreeMap<u64, Arc<Scope>>,
    free: Option<std::collections::BTreeSet<usize>>,
}
impl GroupRef for Arc<GroupInner> {
    type State = GroupState;
    fn state(&self) -> &Mutex<GroupState> {
        &self.state
    }
}
impl Admits for GroupState {
    fn admits(&self) -> bool {
        !self.closing
    }
    fn close(&mut self) {
        self.closing = true;
    }
}

/// A non-owning placement capability. Cloning it cannot retain running workers
/// after its system has successfully shut down.
#[derive(Clone)]
pub struct ExecutionGroup {
    pub(crate) inner: Weak<GroupInner>,
    selection: Option<usize>,
}
impl std::fmt::Debug for ExecutionGroup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionGroup")
            .field("name", &self.name())
            .finish()
    }
}
impl ExecutionGroup {
    pub fn name(&self) -> Option<String> {
        self.inner.upgrade().map(|g| g.name.clone())
    }
    /// Async worker count, native actor-slot count, or pinned shard count.
    /// Excludes helper, owner, join-coordinator and system-control threads.
    pub fn worker_budget(&self) -> Option<usize> {
        self.inner.upgrade().map(|g| g.profile.workers())
    }
    pub fn profile(&self) -> Option<ExecutionProfile> {
        self.inner.upgrade().map(|g| g.profile.clone())
    }
    /// Select a pinned runtime shard or persistent native actor-thread slot.
    /// Shared multi-thread async pools have no stable worker-index placement.
    pub fn shard(&self, index: usize) -> Result<Self, SystemError> {
        let group = self.inner.upgrade().ok_or(SystemError::Closed)?;
        if matches!(group.profile, ExecutionProfile::AsyncPool { .. })
            || index >= group.shard_count()
        {
            return Err(SystemError::InvalidShard);
        }
        if lock(&group.state).closing {
            return Err(SystemError::Closed);
        }
        Ok(Self {
            inner: self.inner.clone(),
            selection: Some(index),
        })
    }
    pub fn is_closed(&self) -> bool {
        self.inner
            .upgrade()
            .map(|g| lock(&g.state).closing)
            .unwrap_or(true)
    }
    /// The group's attached actors not yet published, in id order (tier 0,
    /// out of band). Scopes whose actor is not attached yet are skipped, and
    /// so are scopes whose actor is published while helpers keep them alive
    /// (counted in [`GroupSnapshot::helpers_draining`]). Empty once the
    /// group is gone.
    ///
    /// [`GroupSnapshot::helpers_draining`]: crate::introspection::GroupSnapshot::helpers_draining
    pub fn actors(&self) -> Vec<crate::introspection::ActorInfo> {
        self.inner
            .upgrade()
            .map(|group| group.actors())
            .unwrap_or_default()
    }
    /// The group as it is now; `None` once its system dropped it.
    pub fn snapshot(&self) -> Option<crate::introspection::GroupSnapshot> {
        self.inner.upgrade().map(|group| group.snapshot())
    }
    /// The system this group belongs to (`None` once it is gone).
    pub(crate) fn system_id(&self) -> Option<crate::introspection::SystemId> {
        self.inner.upgrade().map(|g| g.system)
    }
    /// Whether `other` places actors exactly as this group does (the same
    /// group and shard selection).
    pub(crate) fn same_as(&self, other: &ExecutionGroup) -> bool {
        self.inner.ptr_eq(&other.inner) && self.selection == other.selection
    }
    /// A unified start's admission (stage 1, design section 3): under this
    /// group's admission lock, check that it is open and has a slot, then run
    /// `commit` (the start's edge and name, under their own locks); only if
    /// it succeeds is the scope created with the instance's prepared stop
    /// token and exit request. A refusal applies nothing.
    ///
    /// `gate` is an owned child's owner gate (S8, rank 1 of the global lock
    /// order: taken before the group's lock): closed by an ancestor
    /// supervisor's shutdown, it refuses the start (`Closed`), and the new
    /// scope shares it.
    pub(crate) fn reserve_with<R>(
        &self,
        token: StopToken,
        cause: crate::link::LinkedExitReason,
        gate: Option<Arc<Admission>>,
        commit: impl FnOnce() -> Result<R, crate::start::StartError>,
    ) -> Result<(Arc<Scope>, Lease, R), crate::start::StartError> {
        use crate::start::StartError;
        fail_point!("system.reserve" => return Err(StartError::Capacity));
        // A refusal here is decided under the locks (also its trace event:
        // ordered with `SReleaseSlot`).
        let refuse = |error: StartError| {
            crate::lifecycle_trace::commit_point(Some(error.trace_refusal()));
            Err(error)
        };
        // Taken only when used: what the commit does not use is dropped
        // after the admission locks are released.
        let (mut commit, mut parts) = (Some(commit), Some((token, cause)));
        admission::reserve(
            gate.as_deref(),
            || self.inner.upgrade(),
            |admit| {
                let (group, state) = match admit {
                    Reserve::Open(group, state) => (group, state),
                    Reserve::Closed => return refuse(StartError::Closed),
                    Reserve::Gone => return Err(StartError::Closed),
                };
                let id = match next_admission() {
                    Ok(id) => id,
                    Err(error) => return refuse(error.into()),
                };
                let target = match group.choose(state, self.selection) {
                    Ok(target) => target,
                    Err(error) => return refuse(error.into()),
                };
                let Some(commit) = commit.take() else {
                    unreachable!("the commit runs once");
                };
                let committed = match commit() {
                    Ok(committed) => {
                        crate::lifecycle_trace::commit_point(None);
                        committed
                    }
                    Err(error) => {
                        // Undo the slot choice under the same lock: invisible.
                        if let Some(free) = &mut state.free {
                            free.insert(target);
                        }
                        return Err(error);
                    }
                };
                let Some((token, cause)) = parts.take() else {
                    unreachable!("the scope is created once");
                };
                let scope = self.new_scope(group, id, target, gate.clone(), token, cause);
                state.scopes.insert(id, scope.clone());
                Ok((scope.clone(), Lease { scope, root: true }, committed))
            },
        )
    }
    fn new_scope(
        &self,
        group: &Arc<GroupInner>,
        id: u64,
        target: usize,
        parent: Option<Arc<Admission>>,
        token: StopToken,
        cause: crate::link::LinkedExitReason,
    ) -> Arc<Scope> {
        let (ready, _) = watch::channel(StartupState::Pending);
        let (done, _) = watch::channel(false);
        Arc::new(Scope {
            id,
            group: Arc::downgrade(group),
            handle: group.handle(target),
            target,
            selection: self.selection,
            parent,
            token,
            cause,
            state: Mutex::new(ScopeState {
                open: true,
                roots: 1,
                actor: None,
                name: None,
                actor_type: "",
                registrations: Vec::new(),
                ready_at: None,
                ended_at: None,
                position: None,
            }),
            leases: std::sync::atomic::AtomicUsize::new(1),
            ready,
            done,
            cleanup_timeout: std::sync::atomic::AtomicU64::new(
                crate::tasks::DEFAULT_STOP_DEADLINE.as_nanos() as u64,
            ),
            jobs: Mutex::new(None),
            bounds: Mutex::new(Default::default()),
            #[cfg(feature = "lifecycle-trace")]
            start_trace: std::sync::atomic::AtomicU64::new(0),
            members: Mutex::new(Vec::new()),
            owner: Mutex::new(None),
            deadline: OnceLock::new(),
        })
    }
    pub(crate) fn reserve(
        &self,
        parent: Option<Arc<Admission>>,
    ) -> Result<(Arc<Scope>, Lease), SystemError> {
        fail_point!("system.reserve" => return Err(SystemError::Capacity));
        let _parent = parent.as_ref().map(|p| lock(&p.0));
        if _parent.as_deref() == Some(&false) {
            return Err(SystemError::Closed);
        }
        let group = self.inner.upgrade().ok_or(SystemError::Closed)?;
        let mut state = lock(&group.state);
        if state.closing {
            return Err(SystemError::Closed);
        }
        let id = next_admission()?;
        let target = group.choose(&mut state, self.selection)?;
        let scope = self.new_scope(
            &group,
            id,
            target,
            parent.clone(),
            StopToken::new(),
            crate::link::new_linked_exit_reason(),
        );
        state.scopes.insert(id, scope.clone());
        Ok((scope.clone(), Lease { scope, root: true }))
    }
}

#[derive(Debug, Clone)]
pub(crate) enum StartupState {
    Pending,
    Ready,
    Failed(ExitReason),
}
struct ScopeState {
    open: bool,
    roots: usize,
    actor: Option<ChildHandle>,
    name: Option<String>,
    actor_type: &'static str,
    registrations: Vec<crate::registry::RegistrationGuard>,
    ready_at: Option<Instant>,
    ended_at: Option<Instant>,
    /// The supervisor child this scope is (`ChildSpec` name, generation),
    /// set at admission.
    position: Option<(String, u64)>,
}
impl Admits for ScopeState {
    fn admits(&self) -> bool {
        self.open
    }
    fn close(&mut self) {
        self.open = false;
    }
}
pub(crate) struct Scope {
    id: u64,
    target: usize,
    selection: Option<usize>,
    group: Weak<GroupInner>,
    pub(crate) handle: Handle,
    parent: Option<Arc<Admission>>,
    pub(crate) token: StopToken,
    pub(crate) cause: crate::link::LinkedExitReason,
    state: Mutex<ScopeState>,
    /// Outstanding leases: this scope's own and its members'. Outside the
    /// state lock, so S8's adoption, which runs under the parent's
    /// exit-request lock, never takes the scope state that readiness holds
    /// while it takes that exit request (Codex review of #335). A decrement
    /// to zero is decided under the state lock (`Lease::drop`).
    leases: std::sync::atomic::AtomicUsize,
    ready: watch::Sender<StartupState>,
    done: watch::Sender<bool>,
    /// The actor's cleanup deadline (deferred-replies §5): the supervisor's
    /// `shutdown_timeout` or the system's remaining grace, in nanoseconds.
    cleanup_timeout: std::sync::atomic::AtomicU64,
    /// The actor's job set, for unfinished-job reporting.
    jobs: Mutex<Option<std::sync::Weak<crate::reply::jobs::JobSet>>>,
    /// Per-`ChildSpec` overrides of `Actor::MAX_OUTSTANDING` and
    /// `Actor::MAX_NATIVE_JOBS`, read when the actor instance is created.
    bounds: Mutex<crate::reply::jobs::Bounds>,
    /// The start-trace child this scope admitted (0: not recorded).
    #[cfg(feature = "lifecycle-trace")]
    start_trace: std::sync::atomic::AtomicU64,
    /// S8 (unified start 4.1): the linked children this scope owns, in
    /// admission order. A leaf lock, taken under the owner's exit request.
    members: Mutex<Vec<ChildHandle>>,
    /// S8: this scope's membership lease on its owner's scope, released at
    /// this scope's completion, so the owner's generation ends only after
    /// every owned member's (`GenDoneMeansOwnedDone`).
    owner: Mutex<Option<Lease>>,
    /// S8: the scope deadline's timer was armed.
    deadline: OnceLock<()>,
}
impl Scope {
    /// The admission gate of this scope's ancestor supervisor (`None`: the
    /// scope answers only to its system). An owned child's scope shares it,
    /// so an ancestor's shutdown closes the whole owned subtree (S1).
    pub(crate) fn owner_gate(&self) -> Option<Arc<Admission>> {
        self.parent.clone()
    }
    /// S8: own `child`, a linked child admitted to a group of this scope's
    /// system. Called in the start's commit under this scope's actor's exit
    /// request, after the check that its exit has not begun: so its root
    /// lease is still held and the scope is not finished. The returned
    /// lease is the child scope's membership; the first member arms the
    /// scope deadline.
    pub(crate) fn adopt_member(self: &Arc<Self>, child: ChildHandle) -> Lease {
        {
            let mut members = lock(&self.members);
            members.retain(member_pending);
            members.push(child);
        }
        // A live owner holds its own lease, so the count is not zero here.
        self.leases
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Lease {
            scope: self.clone(),
            root: false,
        }
    }
    /// S8: keep the owner's membership lease until this scope completes.
    pub(crate) fn set_owner(&self, lease: Lease) {
        *lock(&self.owner) = Some(lease);
    }
    /// Members whose own scope has not completed: alive, or exited with
    /// owned members of their own still pending (ownership is transitive,
    /// so the deadline must reach through a published intermediate).
    fn pending_members(&self) -> Vec<ChildHandle> {
        let mut members = lock(&self.members);
        members.retain(member_pending);
        members.clone()
    }
    /// S8, at the owner's publication (`PPublish`): every live member gets
    /// the parent's exit as `Shutdown` (E3) unless that exit is abnormal
    /// and still reaches it through its link (its notice carries the
    /// reason), or it is already exiting (it keeps its own reason). So a
    /// `Normal` parent exit, which alone would leave a linked member running
    /// or end a trapping one `Normal`, ends every member `Shutdown`, and
    /// unlinked members are stopped too. Called in the owner's publication
    /// (also after a runtime drop), after its destruction and the trace's
    /// `PPublish`, before its link notices are delivered, so a trapping
    /// member dispatches this exit first. Delivered directly, not through
    /// the member's scope, so a member still in `started()` finishes its
    /// init (its admission stays open).
    ///
    /// Returns the members skipped because the parent's notice is expected
    /// to carry its reason; [`Scope::stop_unnotified`] rechecks them once the
    /// notices are delivered.
    pub(crate) fn stop_members(
        &self,
        owner: crate::ActorId,
        reason: &ExitReason,
    ) -> Vec<ChildHandle> {
        let mut expecting = Vec::new();
        for member in self.pending_members() {
            if member.exit_reason().is_some() {
                continue;
            }
            if link::lock_request(&member.signal_target().request).exit_pending() {
                continue;
            }
            if !matches!(reason, ExitReason::Normal) && member.links().contains(&owner) {
                expecting.push(member);
                continue;
            }
            // Checked again under the member's exit-request lock: a reason
            // that arrived since is kept, not replaced.
            link::polite_stop_if_unsignalled(member.signal_target());
        }
        expecting
    }
    /// S8: the members [`Scope::stop_members`] left to their link notice
    /// whose notice was fenced off (`fenced`: they unlinked between that
    /// decision and the delivery) get the polite `Shutdown` instead of
    /// waiting for the deadline kill (Codex review of 0.9, item 6). Applied
    /// atomically, only if no exit began or was queued meanwhile.
    pub(crate) fn stop_unnotified(&self, expecting: Vec<ChildHandle>, fenced: &[crate::ActorId]) {
        for member in expecting {
            if fenced.contains(&member.id()) {
                link::polite_stop_if_unsignalled(member.signal_target());
            }
        }
    }
    /// S8, the scope deadline: kill every live member, exiting ones
    /// included, and their owned members in turn (ownership is transitive).
    fn kill_members(&self) {
        // An explicit worklist: a deep tree must not grow the stack.
        let mut pending = self.pending_members();
        while let Some(member) = pending.pop() {
            if member.exit_reason().is_none() {
                member.exit_from(crate::ActorId::EXTERNAL, ExitReason::Kill, true);
            }
            if let Some(scope) = member.signal_target().meta.scope() {
                pending.extend(scope.pending_members());
            }
        }
    }
    /// S8: from this scope's actor's exit begin (its stop token: every exit
    /// cancels it, a signal at once, the run loop's own exits before
    /// `stopped()`), wait the actor's `shutdown_timeout`, then kill every
    /// live member. Anchored at the exit begin, so an owner stuck in
    /// `stopped()` delays nothing. Holds no lease: the owner's generation
    /// does not wait for the timer.
    /// Armed once, after the commit that adopted the first member (outside
    /// the commit's locks).
    pub(crate) fn arm_scope_deadline(self: &Arc<Self>) {
        if self.deadline.set(()).is_err() {
            return;
        }
        let token = self.token.clone();
        let scope = Arc::downgrade(self);
        drop(self.handle.spawn(async move {
            token.cancelled().await;
            let Some(timeout) = scope.upgrade().map(|s| s.cleanup_timeout()) else {
                return;
            };
            // Measured from when this task observes the exit begin (at
            // once unless its runtime is starved): a relative sleep, which
            // stays on the runtime's own clock (paused Tokio time, the
            // simulator) whichever thread began the exit.
            rt::sleep(timeout).await;
            if let Some(scope) = scope.upgrade() {
                crate::lifecycle_trace::start_scope_deadline(&scope.cause, || scope.kill_members());
            }
        }));
    }
    pub(crate) fn set_bounds(&self, bounds: crate::reply::jobs::Bounds) {
        *lock(&self.bounds) = bounds;
    }
    pub(crate) fn bounds(&self) -> crate::reply::jobs::Bounds {
        *lock(&self.bounds)
    }
    /// Shorten the cleanup deadline that bounds the actor's job join.
    pub(crate) fn set_cleanup_timeout(&self, timeout: Duration) {
        let nanos = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
        self.cleanup_timeout
            .fetch_min(nanos, std::sync::atomic::Ordering::AcqRel);
    }
    pub(crate) fn cleanup_timeout(&self) -> Duration {
        Duration::from_nanos(
            self.cleanup_timeout
                .load(std::sync::atomic::Ordering::Acquire),
        )
    }
    pub(crate) fn set_jobs(&self, jobs: std::sync::Weak<crate::reply::jobs::JobSet>) {
        *lock(&self.jobs) = Some(jobs);
    }
    /// Jobs still running after the actor's death (job cleanup incomplete).
    fn unfinished_jobs(&self) -> usize {
        // Upgrade outside the lock: the upgraded set may be the last
        // reference, and its destruction must not run under it.
        let jobs = lock(&self.jobs).clone();
        jobs.as_ref()
            .and_then(std::sync::Weak::upgrade)
            .map_or(0, |jobs| jobs.running())
    }
    pub(crate) fn group(&self) -> ExecutionGroup {
        ExecutionGroup {
            inner: self.group.clone(),
            // Native slots are exclusively leased by the current scope. New
            // actors may use another free slot; pinned shards retain affinity.
            selection: self.group.upgrade().and_then(|group| {
                matches!(group.profile, ExecutionProfile::PinnedShards { .. })
                    .then_some(self.selection)
                    .flatten()
            }),
        }
    }
    pub(crate) fn ready_rx(&self) -> watch::Receiver<StartupState> {
        self.ready.subscribe()
    }
    /// The supervisor's readiness barrier: ready, or the reason the actor
    /// ended before it.
    pub(crate) async fn wait_ready(&self) -> Result<(), String> {
        let mut ready = self.ready_rx();
        loop {
            let state = ready.borrow_and_update().clone();
            match state {
                StartupState::Ready => return Ok(()),
                StartupState::Failed(reason) => {
                    return Err(format!("actor stopped before becoming ready: {reason}"))
                }
                StartupState::Pending => (),
            }
            if ready.changed().await.is_err() {
                return Err(SystemError::Closed.to_string());
            }
        }
    }
    pub(crate) async fn joined(&self) {
        let _ = wait_true(self.done.subscribe()).await;
    }
    pub(crate) fn stop(&self, reason: ExitReason) {
        admission::close(&self.state, |state| {
            if state.ended_at.is_none() {
                state.ended_at = Some(Instant::now());
            }
        });
        link::request_stop(&self.cause, reason, || self.token.cancel());
    }
    pub(crate) fn close_admission(&self) {
        admission::close(&self.state, |_| {});
    }
    /// The parent's exit signal to this scope's actor (design E3): the
    /// supervisor or system is the parent. Admission closes for the managed
    /// tree at once (B), but nothing is committed for the actor: a
    /// non-trapping actor begins exit with `reason` without `stopped()`
    /// (`Normal` is ignored), a trapping one gets a parent exit queued behind
    /// its messages, which ends it through `stopped()`. Before the actor is
    /// attached this is an ordinary stop.
    pub(crate) fn signal_parent(&self, reason: ExitReason) {
        let child = {
            let mut state = lock(&self.state);
            state.open = false;
            if state.ended_at.is_none() {
                state.ended_at = Some(Instant::now());
            }
            state.actor.clone()
        };
        match child {
            Some(child) => child.exit_from(crate::ActorId::EXTERNAL, reason, true),
            None => self.stop(reason),
        }
    }
    /// The parent's kill (E3 escalation at `shutdown_timeout` or grace): the
    /// actor ends `Killed`, skipping a `stopped()` that has not begun.
    pub(crate) fn kill(&self) {
        let child = {
            let mut state = lock(&self.state);
            state.open = false;
            state.actor.clone()
        };
        match child {
            Some(child) => child.exit_from(crate::ActorId::EXTERNAL, ExitReason::Kill, true),
            None => self.stop(ExitReason::Killed),
        }
    }
    pub(crate) fn register(
        &self,
        name: &str,
        id: crate::ActorId,
        actor: impl Clone + Send + Sync + 'static,
        handle: crate::ChildHandle,
    ) -> Result<(), crate::registry::ManagedRegistrationError> {
        fail_point!("registry.before_register" => {
            return Err(crate::registry::ManagedRegistrationError::OwnerClosed)
        });
        let parent = self.parent.as_ref().map(|p| lock(&p.0));
        let Some(group) = self.group.upgrade() else {
            return Err(crate::registry::ManagedRegistrationError::OwnerClosed);
        };
        let group = lock(&group.state);
        let mut state = lock(&self.state);
        if parent.as_deref() == Some(&false)
            || group.closing
            || !state.open
            || self.token.is_cancelled()
        {
            return Err(crate::registry::ManagedRegistrationError::OwnerClosed);
        }
        state.registrations.push(crate::registry::register_owned(
            name,
            id,
            actor,
            Some(handle),
        )?);
        if state.name.is_none() {
            state.name = Some(name.to_owned());
        }
        Ok(())
    }
    /// A supervisor admitted this scope as generation `generation` of
    /// `child` (introspection: `ActorInfo::supervisor`).
    pub(crate) fn set_position(&self, child: &str, generation: u64) {
        let mut state = lock(&self.state);
        state.name = Some(child.to_owned());
        state.position = Some((child.to_owned(), generation));
    }
    pub(crate) fn position(&self) -> Option<crate::introspection::SupervisorPosition> {
        lock(&self.state)
            .position
            .as_ref()
            .map(
                |(child, generation)| crate::introspection::SupervisorPosition {
                    child: child.clone(),
                    generation: *generation,
                    restarts: generation.saturating_sub(1),
                },
            )
    }
    pub(crate) fn system_id(&self) -> Option<crate::introspection::SystemId> {
        self.group.upgrade().map(|group| group.system)
    }
    pub(crate) fn attach<A>(&self, child: ChildHandle) {
        let mut state = lock(&self.state);
        state.actor = Some(child);
        state.actor_type = std::any::type_name::<A>();
    }
    fn diagnostic(&self) -> Option<ActorDiagnostic> {
        let state = lock(&self.state);
        let actor = state.actor.as_ref()?;
        // Tier 1: the open message turn, read out of band from the actor's
        // activity slot (the age is the coarse clock's, to 5 ms).
        #[cfg(feature = "introspection")]
        let (message_type, turn_age) = match actor.signal_target().meta.activity().open_message() {
            Some((message, age)) => (Some(message), age),
            None => (None, None),
        };
        #[cfg(not(feature = "introspection"))]
        let (message_type, turn_age) = (None, None);
        Some(ActorDiagnostic {
            id: actor.id(),
            name: state.name.clone(),
            actor_type: state.actor_type,
            message_type,
            turn_age,
        })
    }
    pub(crate) fn child(&self) -> Option<ChildHandle> {
        lock(&self.state).actor.clone()
    }
    pub(crate) fn can_start(&self) -> bool {
        let _parent = self.parent.as_ref().map(|p| lock(&p.0));
        if _parent.as_deref() == Some(&false) {
            return false;
        }
        let Some(g) = self.group.upgrade() else {
            return false;
        };
        let group = lock(&g.state);
        let scope = lock(&self.state);
        !group.closing && scope.open && !self.token.is_cancelled()
    }
    /// Whether the scope still admits its actor (its owner's gate, the group
    /// and the scope), not counting a stop request: an administrative stop
    /// before `started()` waits for the start (OTP), it does not close it.
    pub(crate) fn admission_open(&self) -> bool {
        let _parent = self.parent.as_ref().map(|p| lock(&p.0));
        if _parent.as_deref() == Some(&false) {
            return false;
        }
        let Some(g) = self.group.upgrade() else {
            return false;
        };
        let group = lock(&g.state);
        let scope = lock(&self.state);
        !group.closing && scope.open
    }
    /// A reserved (supervised) start's commit (design 3): `commit` runs
    /// under the owner's admission gate, the group's lock and this scope's
    /// state, so neither the supervisor's closure, the group's, nor the
    /// generation's own (a recovery round's `stop`) can let a name appear
    /// after it (Codex review of 0.9, item 9). `commit` takes the registry
    /// lock inside the scope state, the order `Scope::register` already
    /// uses (gate, group, scope state, registry).
    pub(crate) fn admit_commit<R>(
        &self,
        commit: impl FnOnce() -> Result<R, crate::start::StartError>,
    ) -> Result<R, crate::start::StartError> {
        let refuse = || {
            crate::lifecycle_trace::commit_point(Some("closed"));
            Err(crate::start::StartError::Closed)
        };
        admission::admit_commit(
            self.parent.as_deref(),
            || self.group.upgrade(),
            &self.state,
            || self.token.is_cancelled(),
            refuse,
            commit,
        )
    }
    /// The readiness commit of a unified start (design 5.1): under this
    /// scope's admission (its owner's gate, the group, the scope), `decide`
    /// gets whether admission is open and returns its result and whether the
    /// instance became ready, which then marks the scope ready.
    pub(crate) fn ready_commit<R>(&self, decide: impl FnOnce(bool) -> (R, bool)) -> R {
        admission::ready_commit(
            self.parent.as_deref(),
            || self.group.upgrade(),
            &self.state,
            decide,
            |scope| {
                scope.ready_at = Some(Instant::now());
                self.ready.send_replace(StartupState::Ready);
            },
        )
    }
    /// The start-trace child this scope admitted.
    #[cfg(feature = "lifecycle-trace")]
    pub(crate) fn set_start_trace(&self, c: u64) {
        self.start_trace
            .store(c, std::sync::atomic::Ordering::Release);
    }
    /// A start's label: the diagnostic name until a name is registered.
    pub(crate) fn set_label(&self, label: &str) {
        let mut state = lock(&self.state);
        if state.name.is_none() {
            state.name = Some(label.to_owned());
        }
    }
    pub(crate) fn end_running(&self) {
        let mut state = lock(&self.state);
        if state.ended_at.is_none() {
            state.ended_at = Some(Instant::now());
        }
    }
    pub(crate) fn was_stable(&self, interval: Duration) -> bool {
        let state = lock(&self.state);
        match (state.ready_at, state.ended_at) {
            (Some(ready), Some(end)) => end.saturating_duration_since(ready) >= interval,
            _ => false,
        }
    }
    pub(crate) fn exited(&self, reason: ExitReason) {
        self.stop(reason.clone());
        let pending = matches!(*self.ready.borrow(), StartupState::Pending);
        if pending {
            self.ready.send_replace(StartupState::Failed(reason));
        }
    }
    fn lease(self: &Arc<Self>, root: bool) -> Result<Lease, SystemError> {
        let parent = self.parent.as_ref().map(|p| lock(&p.0));
        if parent.as_deref() == Some(&false) {
            return Err(SystemError::Closed);
        }
        let Some(g) = self.group.upgrade() else {
            return Err(SystemError::Closed);
        };
        let group = lock(&g.state);
        let mut state = lock(&self.state);
        if group.closing || !state.open || self.token.is_cancelled() {
            return Err(SystemError::Closed);
        }
        self.leases
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if root {
            state.roots += 1;
        }
        Ok(Lease {
            scope: self.clone(),
            root,
        })
    }
    pub(crate) fn actor_lease(self: &Arc<Self>) -> Result<Lease, SystemError> {
        self.lease(true)
    }
    /// A blocking job's lease, held until its native body ends: the scope
    /// is not joined (cleanup incomplete) while the work still runs.
    pub(crate) fn job_lease(self: &Arc<Self>) -> Result<Lease, SystemError> {
        self.lease(false)
    }
    /// Dispatch the actor root to its reserved worker or runtime shard.
    /// Dispatch a committed actor to its worker. The future comes back if
    /// the group or its worker is gone (dropped mid-shutdown).
    pub(crate) fn dispatch_actor<F>(
        &self,
        future: F,
    ) -> Result<(), std::pin::Pin<Box<dyn Future<Output = ()> + Send>>>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        fail_point!("system.dispatch_actor" => return Err(Box::pin(future)));
        match self.group.upgrade() {
            Some(group) => group.dispatch(self.target, future),
            None => Err(Box::pin(future)),
        }
    }
    /// Internal lifecycle cleanup is deliberately not cancelled with ordinary
    /// helpers: its lease must survive until the owned subtree actually joins.
    pub(crate) fn track_lifecycle<F>(self: &Arc<Self>, future: F) -> Result<(), SystemError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let lease = self.lease(false)?;
        drop(self.handle.spawn(Tracked { future, lease }));
        Ok(())
    }
    pub(crate) fn spawn_framework<F>(self: &Arc<Self>, future: F) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        match self.lease(false) {
            Ok(lease) => {
                let token = self.token.clone();
                self.handle.spawn(Tracked {
                    future: async move {
                        let _ = select(Box::pin(token.cancelled()), Box::pin(future)).await;
                    },
                    lease,
                })
            }
            Err(_) => {
                drop(future);
                let task = self.handle.spawn(async {});
                task.abort();
                task
            }
        }
    }
    pub(crate) fn spawn_helper<F>(
        self: &Arc<Self>,
        future: F,
    ) -> Result<ScopedTask<F::Output>, SystemError>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let lease = self.lease(false)?;
        let token = self.token.clone();
        let work = async move {
            match select(
                Box::pin(token.cancelled()),
                Box::pin(std::panic::AssertUnwindSafe(future).catch_unwind()),
            )
            .await
            {
                Either::Left(_) => Err(HelperError::Cancelled),
                Either::Right((Ok(value), _)) => Ok(value),
                Either::Right((Err(payload), _)) => {
                    let message = crate::error::panic_message(&*payload);
                    // The payload's destructor is user code (L6).
                    crate::mailbox::dispose_panic(payload);
                    Err(HelperError::Panicked(message))
                }
            }
        };
        Ok(ScopedTask(self.handle.spawn(Tracked {
            future: work,
            lease,
        })))
    }

    pub(crate) fn spawn_blocking_helper<F, T>(
        self: &Arc<Self>,
        work: F,
    ) -> Result<ScopedTask<T>, SystemError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let lease = self.lease(false)?;
        let token = self.token.clone();
        let owned = BlockingWork { work, lease };
        Ok(ScopedTask(
            self.handle.spawn_blocking(move || owned.run(token)),
        ))
    }
}

// Keep work and lease captured together, so cancellation of a queued blocking
// helper destroys its payload before releasing scope ownership.
struct BlockingWork<F> {
    work: F,
    lease: Lease,
}
impl<F, T> BlockingWork<F>
where
    F: FnOnce() -> T,
{
    fn run(self, token: StopToken) -> Result<T, HelperError> {
        let Self {
            work,
            lease: _lease,
        } = self;
        if token.is_cancelled() {
            drop(work);
            return Err(HelperError::Cancelled);
        }
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).map_err(|p| {
            let message = crate::error::panic_message(&*p);
            // The payload's destructor is user code (L6).
            crate::mailbox::dispose_panic(p);
            HelperError::Panicked(message)
        })
    }
}

pub(crate) struct Lease {
    scope: Arc<Scope>,
    root: bool,
}
impl Drop for Lease {
    fn drop(&mut self) {
        let (last, roots_done, registrations) = {
            let mut state = lock(&self.scope.state);
            let last = self
                .scope
                .leases
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel)
                == 1;
            if self.root {
                state.roots -= 1;
            }
            let roots_done = state.roots == 0;
            if roots_done {
                state.open = false;
            }
            let registrations = if last {
                std::mem::take(&mut state.registrations)
            } else {
                Vec::new()
            };
            (last, roots_done, registrations)
        };
        if roots_done {
            self.scope.token.cancel();
            let pending = matches!(*self.scope.ready.borrow(), StartupState::Pending);
            if pending {
                let reason = self
                    .scope
                    .child()
                    .and_then(|c| c.exit_reason())
                    .or_else(|| {
                        crate::link::lock_request(&self.scope.cause)
                            .reason()
                            .cloned()
                    })
                    .unwrap_or(ExitReason::Killed);
                self.scope.ready.send_replace(StartupState::Failed(reason));
            }
        }
        if last {
            drop(registrations);
            // The scope's owned work is done (`Start.tla` WorkDoneC), then its
            // slot is released under the group lock (ReleaseSlot).
            #[cfg(feature = "lifecycle-trace")]
            let c = self
                .scope
                .start_trace
                .load(std::sync::atomic::Ordering::Acquire);
            #[cfg(not(feature = "lifecycle-trace"))]
            let c = 0;
            crate::lifecycle_trace::start_emit(c, || {
                crate::lifecycle_trace::StartEvent::new("SWorkDone", c)
            });
            if let Some(g) = self.scope.group.upgrade() {
                g.remove_scope(self.scope.id, c);
            }
            self.scope.done.send_replace(true);
            // Every member finished: drop their handles, which an `ActorRef`
            // keeping this scope alive would otherwise retain.
            let members = std::mem::take(&mut *lock(&self.scope.members));
            drop(members);
            // S8: this generation is done, so its owner's may end too. Taken
            // out of the lock before the lease drops (it locks the owner).
            let owner = lock(&self.scope.owner).take();
            drop(owner);
        }
    }
}

pin_project_lite::pin_project! {
    /// Future payload drops before its scope lease, including never-polled tasks.
    pub(crate) struct Tracked<F> {
        #[pin]
        pub(crate) future: F,
        pub(crate) lease: Lease,
    }
}
impl<F: Future> Future for Tracked<F> {
    type Output = F::Output;
    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        self.project().future.poll(cx)
    }
}

/// S8: a member is pending until its own scope completes (it may have
/// exited while members it owns still run).
fn member_pending(member: &ChildHandle) -> bool {
    member.exit_reason().is_none()
        || member
            .signal_target()
            .meta
            .scope()
            .is_some_and(|scope| !*scope.done.borrow())
}

#[cfg(test)]
mod coordinator_tests {
    use super::*;

    /// Codex review of #335, item 3: a supervised generation's commit runs
    /// under its own scope's state lock (so a recovery round's close waits
    /// for it), and once only that scope is closed (its gate and group
    /// still open) a later commit refuses without running.
    #[tokio::test]
    async fn a_reserved_commit_holds_its_scope_and_refuses_once_closed() {
        let system = ActorSystem::new().unwrap();
        let group = system.async_group("admit-commit", 2).unwrap();
        let (scope, lease) = group.reserve(None).unwrap();
        let ran = scope.admit_commit(|| {
            assert!(
                matches!(
                    scope.state.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ),
                "the commit ran without the scope's state lock"
            );
            Ok(())
        });
        assert!(ran.is_ok());
        scope.close_admission();
        let refused: Result<(), _> = scope.admit_commit(|| panic!("committed after the close"));
        assert!(matches!(refused, Err(crate::start::StartError::Closed)));
        drop(lease);
        assert!(system.shutdown(LIMIT).await.complete);
    }

    /// Codex review of #337, item 4: a refused reservation (closed owner
    /// gate, closing group) drops the unused commit, and what it captured,
    /// after the admission locks are released, as before the cores were
    /// shared.
    #[tokio::test]
    async fn a_refused_reservation_drops_its_commit_after_the_locks() {
        struct Probe(Arc<Admission>, Arc<GroupInner>);
        impl Drop for Probe {
            fn drop(&mut self) {
                assert!(
                    !matches!(
                        self.0 .0.try_lock(),
                        Err(std::sync::TryLockError::WouldBlock)
                    ),
                    "the commit was dropped under the owner's gate"
                );
                assert!(
                    !matches!(
                        self.1.state.try_lock(),
                        Err(std::sync::TryLockError::WouldBlock)
                    ),
                    "the commit was dropped under the group's lock"
                );
            }
        }
        let system = ActorSystem::new().unwrap();
        let group = system.async_group("refused-reservation", 2).unwrap();
        let inner = group.inner.upgrade().unwrap();
        let reserve = |gate: &Arc<Admission>| {
            let probe = Probe(gate.clone(), inner.clone());
            group.reserve_with(
                StopToken::new(),
                crate::link::new_linked_exit_reason(),
                Some(gate.clone()),
                move || -> Result<(), crate::start::StartError> {
                    drop(probe);
                    panic!("a refused reservation ran its commit")
                },
            )
        };
        let closed = Admission::new();
        closed.close();
        assert!(matches!(
            reserve(&closed),
            Err(crate::start::StartError::Closed)
        ));
        inner.close_admission();
        assert!(matches!(
            reserve(&Admission::new()),
            Err(crate::start::StartError::Closed)
        ));
        drop(inner);
        assert!(system.shutdown(LIMIT).await.complete);
    }
    use crate::tasks::Actor;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    const LIMIT: Duration = Duration::from_secs(10);
    struct Worker(Arc<AtomicUsize>);
    impl Actor for Worker {
        async fn stopped(&mut self, _: &crate::tasks::Context<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    struct FaultUnit {
        allow_emergency: AtomicBool,
        done: watch::Sender<bool>,
    }
    impl ShutdownUnit for FaultUnit {
        fn close_admission(&self) {}
        fn stop(&self) {
            panic!("injected system coordinator fault");
        }
        fn stop_remaining(&self) {
            assert!(
                self.allow_emergency.load(Ordering::SeqCst),
                "injected emergency stop fault"
            );
            self.done.send_replace(true);
        }
        fn joined(&self) -> BoxFuture<'_, ()> {
            Box::pin(async move {
                wait_true(self.done.subscribe()).await;
            })
        }
        fn is_done(&self) -> bool {
            *self.done.borrow()
        }
        fn failure(&self) -> Option<String> {
            None
        }
    }
    #[tokio::test]
    async fn coordinator_fault_stops_all_targets_and_retains_owned_cleanup() {
        crate::test_wait::within(
            concat!(
                module_path!(),
                "::coordinator_fault_stops_all_targets_and_retains_owned_cleanup"
            ),
            async move {
                use crate::tasks::ActorStart;
                let system = ActorSystem::new().unwrap();
                let group = system.async_group("coordinator-fault", 1).unwrap();
                let stopped = Arc::new(AtomicUsize::new(0));
                let first = Worker(stopped.clone())
                    .with_options(&group)
                    .spawn()
                    .unwrap();
                let second = Worker(stopped.clone())
                    .with_options(&group)
                    .spawn()
                    .unwrap();
                first.ready().await.unwrap();
                second.ready().await.unwrap();
                let (done, _) = watch::channel(false);
                let fault = Arc::new(FaultUnit {
                    allow_emergency: AtomicBool::new(false),
                    done,
                });
                system.inner.register_unit(fault.clone()).unwrap();
                let mut report = system.shutdown(Duration::from_millis(30)).await;
                assert!(!report.complete);
                // The report is a snapshot, not an acknowledgement that the coordinator
                // ran. Under full-suite load its 30ms deadline can precede the fault.
                // Refresh with bounded, yielding waits until that diagnostic is visible.
                report = rt::timeout(LIMIT, async move {
                    while !report
                        .coordinator_failures
                        .iter()
                        .any(|e| e.contains("injected system coordinator fault"))
                    {
                        // Yield even if a regressed coordinator closes its done watch:
                        // wait() can then return immediately, and LIMIT must still fire.
                        rt::sleep(Duration::from_millis(1)).await;
                        report = report.wait(Duration::ZERO).await;
                    }
                    report
                })
                .await
                .expect("coordinator did not report its injected failure");
                assert!(report
                    .coordinator_failures
                    .iter()
                    .any(|e| e.contains("injected system coordinator fault")));
                tokio::time::timeout(LIMIT, first.join()).await.unwrap();
                tokio::time::timeout(LIMIT, second.join()).await.unwrap();
                assert_eq!(stopped.load(Ordering::SeqCst), 2);
                assert!(!*system.inner.control.done.borrow());
                drop(system); // pending report + coordinator retain runtime ownership
                fault.allow_emergency.store(true, Ordering::SeqCst);
                let report = report.wait(LIMIT).await;
                assert!(report.complete);
                assert!(!report.coordinator_failures.is_empty());
                assert!(report.coordinator_failures.len() <= 16);
            },
        )
        .await;
    }
    #[tokio::test]
    async fn emergency_cleanup_does_not_resignal_an_already_finished_faulting_unit() {
        crate::test_wait::within(
            concat!(
                module_path!(),
                "::emergency_cleanup_does_not_resignal_an_already_finished_faulting_unit"
            ),
            async move {
                let system = ActorSystem::new().unwrap();
                let (done, _) = watch::channel(false);
                let fault = Arc::new(FaultUnit {
                    allow_emergency: AtomicBool::new(false),
                    done,
                });
                system.inner.register_unit(fault.clone()).unwrap();
                let report = system.shutdown(Duration::from_millis(30)).await;
                assert!(!report.complete);
                // Another owner finishes it; its stop method remains permanently broken.
                fault.done.send_replace(true);
                let report = report.wait(LIMIT).await;
                assert!(report.complete);
                assert!(!report.coordinator_failures.is_empty());
            },
        )
        .await;
    }
}
