// Owner and coordinator threads are compiled out under simulation.
#![cfg_attr(spawned_sim, allow(dead_code))]
use super::*;
use std::{sync::mpsc, thread};

type WorkFuture = BoxFuture<'static, ()>;

enum Work {
    Actor(WorkFuture),
    Stop,
}
struct Target {
    handle: Handle,
    native: Option<mpsc::Sender<Work>>,
}
pub(crate) struct GroupInner {
    pub(super) name: String,
    /// The owning system (introspection).
    pub(super) system: crate::introspection::SystemId,
    pub(super) profile: ExecutionProfile,
    pub(super) state: Mutex<GroupState>,
    targets: Vec<Target>,
    cursor: std::sync::atomic::AtomicUsize,
    finish: mpsc::Sender<()>,
    #[cfg(spawned_sim)]
    sim_done: Mutex<Option<watch::Sender<bool>>>,
    pub(super) done: watch::Receiver<bool>,
    pub(super) failures: Arc<Mutex<Vec<String>>>,
}
impl GroupInner {
    /// Simulation: every async group maps onto the thread's one simulated
    /// executor; there are no owner or coordinator threads, so retirement is
    /// published as soon as the last scope leaves. Native and pinned groups
    /// need OS threads and are rejected.
    #[cfg(spawned_sim)]
    pub(super) fn new(
        system: crate::introspection::SystemId,
        name: String,
        profile: ExecutionProfile,
        borrowed: Option<Handle>,
    ) -> Result<Arc<Self>, SystemError> {
        let ExecutionProfile::AsyncPool { .. } = profile else {
            return Err(SystemError::Runtime(format!(
                "spawned_sim: execution group {name} needs OS threads ({profile:?}); \
                 only async groups run under the simulation backend"
            )));
        };
        let (finish, _) = mpsc::channel();
        let (done_tx, done) = watch::channel(false);
        let handle = borrowed.unwrap_or_else(rt::sim::ambient_handle);
        Ok(Arc::new(Self {
            system,
            name,
            profile,
            state: Mutex::new(GroupState {
                closing: false,
                retiring: false,
                scopes: BTreeMap::new(),
                free: None,
            }),
            targets: vec![Target {
                handle,
                native: None,
            }],
            cursor: std::sync::atomic::AtomicUsize::new(0),
            finish,
            sim_done: Mutex::new(Some(done_tx)),
            done,
            failures: Arc::new(Mutex::new(Vec::new())),
        }))
    }
    #[cfg(not(spawned_sim))]
    pub(super) fn new(
        system: crate::introspection::SystemId,
        name: String,
        profile: ExecutionProfile,
        borrowed: Option<Handle>,
    ) -> Result<Arc<Self>, SystemError> {
        let stop = CancellationToken::new();
        let mut owners = Vec::new();
        let mut targets = Vec::new();
        let result = (|| -> Result<(), SystemError> {
            match &profile {
                ExecutionProfile::AsyncPool { workers } => {
                    let handle = match borrowed {
                        Some(handle) => handle,
                        None => build_runtime(
                            format!("spawned-{name}"),
                            *workers,
                            None,
                            stop.clone(),
                            &mut owners,
                        )?,
                    };
                    targets.push(Target {
                        handle,
                        native: None,
                    });
                }
                ExecutionProfile::PinnedShards { cpus } => {
                    for (index, cpu) in cpus.iter().enumerate() {
                        let handle = build_runtime(
                            format!("spawned-{name}-shard-{index}"),
                            0,
                            Some(*cpu),
                            stop.clone(),
                            &mut owners,
                        )
                        .map_err(|error| {
                            SystemError::Runtime(format!("pinned shard {index} failed: {error}"))
                        })?;
                        targets.push(Target {
                            handle,
                            native: None,
                        });
                    }
                }
                ExecutionProfile::ThreadPool {
                    workers,
                    helper_workers,
                } => {
                    let helper = build_runtime(
                        format!("spawned-{name}-helper"),
                        *helper_workers,
                        None,
                        stop.clone(),
                        &mut owners,
                    )?;
                    for index in 0..*workers {
                        let (sender, receiver) = mpsc::channel();
                        let handle = helper.clone();
                        let worker = thread::Builder::new()
                            .name(format!("spawned-{name}-actor-{index}"))
                            .spawn(move || {
                                while let Ok(Work::Actor(future)) = receiver.recv() {
                                    if let Err(payload) = std::panic::catch_unwind(
                                        std::panic::AssertUnwindSafe(|| handle.block_on(future)),
                                    ) {
                                        // User code (the payload's destructor,
                                        // a subscriber) must not end this
                                        // worker: later actors run on it.
                                        let message = crate::error::panic_message(&*payload);
                                        crate::mailbox::dispose_panic(payload);
                                        crate::actor_cleanup::log_safely(|| {
                                            tracing::error!("native actor root unwound: {message}");
                                        });
                                    }
                                }
                            })
                            .map_err(|e| SystemError::Runtime(e.to_string()))?;
                        owners.push(worker);
                        targets.push(Target {
                            handle: helper.clone(),
                            native: Some(sender),
                        });
                    }
                }
            }
            fail_point!("system.group_start" => {
                return Err(SystemError::Runtime("failpoint system.group_start".into()))
            });
            Ok(())
        })();
        if let Err(error) = result {
            rollback(&stop, &targets, owners);
            return Err(error);
        }
        let owners = Arc::new(Mutex::new(Some(owners)));
        let stopping = stop.clone();
        let joining = owners.clone();
        let native_stop: Vec<_> = targets.iter().filter_map(|t| t.native.clone()).collect();
        let (finish, finished) = mpsc::channel();
        let (done_tx, done) = watch::channel(false);
        let failures = Arc::new(Mutex::new(Vec::new()));
        let errors = failures.clone();
        // Preallocate teardown capacity before admitting actors. A coordinator
        // never runs application work and signals done after actual owner joins,
        // including native/pinned worker TLS destructors and Runtime::drop.
        let coordinator = thread::Builder::new()
            .name(format!("spawned-{name}-join"))
            .spawn(move || {
                let _ = finished.recv();
                stopping.cancel();
                for native in native_stop {
                    let _ = native.send(Work::Stop);
                }
                let owners = lock(&joining).take().unwrap_or_default();
                for owner in owners {
                    if let Err(payload) = owner.join() {
                        lock(&errors).push(crate::error::panic_message(&*payload));
                    }
                }
                done_tx.send_replace(true);
            });
        if let Err(error) = coordinator {
            rollback(&stop, &targets, lock(&owners).take().unwrap_or_default());
            return Err(SystemError::Runtime(error.to_string()));
        }
        let free = if matches!(profile, ExecutionProfile::ThreadPool { .. }) {
            Some((0..targets.len()).collect())
        } else {
            None
        };
        Ok(Arc::new(Self {
            system,
            name,
            profile,
            state: Mutex::new(GroupState {
                closing: false,
                retiring: false,
                scopes: BTreeMap::new(),
                free,
            }),
            targets,
            cursor: std::sync::atomic::AtomicUsize::new(0),
            finish,
            done,
            failures,
        }))
    }
    pub(super) fn choose(
        &self,
        state: &mut GroupState,
        selection: Option<usize>,
    ) -> Result<usize, SystemError> {
        let start = selection
            .unwrap_or_else(|| self.cursor.fetch_add(1, Ordering::Relaxed) % self.targets.len());
        // `ExecutionGroup::shard` is the only source of a selection and
        // rejects indices outside the fixed target list.
        debug_assert!(start < self.targets.len());
        if let Some(free) = &mut state.free {
            let target = if selection.is_some() {
                free.get(&start).copied()
            } else {
                free.range(start..).next().or_else(|| free.first()).copied()
            }
            .ok_or(SystemError::Capacity)?;
            free.remove(&target);
            Ok(target)
        } else {
            Ok(start)
        }
    }
    /// The attached actors not yet published, and the scopes whose actor is
    /// published while helpers keep them (introspection, tier 0). The group
    /// lock is held only to copy the scopes; each scope's lock only to take
    /// its handle; no lock is held across `info()`.
    fn listing(&self) -> (bool, Vec<crate::ChildHandle>, usize) {
        let (closing, scopes) = {
            let state = lock(&self.state);
            (
                state.closing,
                state.scopes.values().cloned().collect::<Vec<_>>(),
            )
        };
        let mut live = Vec::new();
        let mut draining = 0;
        for child in scopes.iter().filter_map(|scope| scope.child()) {
            if child.exit_reason().is_some() {
                draining += 1;
            } else {
                live.push(child);
            }
        }
        live.sort_by_key(crate::ChildHandle::id);
        (closing, live, draining)
    }
    pub(super) fn actors(&self) -> Vec<crate::introspection::ActorInfo> {
        self.listing()
            .1
            .iter()
            .map(crate::ChildHandle::info)
            .collect()
    }
    pub(super) fn snapshot(&self) -> crate::introspection::GroupSnapshot {
        use crate::introspection::{Field, Unavailable};
        let (closing, live, helpers_draining) = self.listing();
        crate::introspection::GroupSnapshot {
            name: self.name.clone(),
            profile: self.profile.clone(),
            worker_budget: self.profile.workers(),
            closing,
            actors: live.iter().map(crate::ChildHandle::info).collect(),
            busy_workers: Field::Unavailable(Unavailable::Feature),
            scheduling_delay: Field::Unavailable(Unavailable::Feature),
            helpers_draining,
        }
    }
    pub(super) fn handle(&self, target: usize) -> Handle {
        self.targets[target].handle.clone()
    }
    pub(super) fn shard_count(&self) -> usize {
        self.targets.len()
    }
    /// Hands the future back when the worker is gone.
    pub(super) fn dispatch<F>(&self, target: usize, future: F) -> Result<(), WorkFuture>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        match &self.targets[target].native {
            Some(sender) => sender
                .send(Work::Actor(Box::pin(future)))
                .map_err(|refused| match refused.0 {
                    Work::Actor(future) => future,
                    Work::Stop => unreachable!("dispatch sends actors only"),
                }),
            None => {
                drop(self.targets[target].handle.spawn(future));
                Ok(())
            }
        }
    }
    pub(super) fn close_admission(&self) {
        admission::close(&self.state, |_| {});
        self.maybe_finish();
    }
    pub(super) fn remove_scope(&self, id: u64, _trace: u64) {
        let removed = {
            let mut state = lock(&self.state);
            let removed = state.scopes.remove(&id);
            crate::lifecycle_trace::start_emit(_trace, || {
                crate::lifecycle_trace::StartEvent::new("SReleaseSlot", _trace)
            });
            if let Some(scope) = &removed {
                if let Some(free) = &mut state.free {
                    free.insert(scope.target);
                }
            }
            removed
        };
        drop(removed);
        self.maybe_finish();
    }
    fn maybe_finish(&self) {
        let finish = {
            let mut state = lock(&self.state);
            if state.closing && state.scopes.is_empty() && !state.retiring {
                state.retiring = true;
                true
            } else {
                false
            }
        };
        if finish {
            let _ = self.finish.send(());
            #[cfg(spawned_sim)]
            if let Some(done) = lock(&self.sim_done).take() {
                done.send_replace(true);
            }
        }
    }
}
fn rollback(stop: &CancellationToken, targets: &[Target], owners: Vec<thread::JoinHandle<()>>) {
    stop.cancel();
    for target in targets {
        if let Some(native) = &target.native {
            let _ = native.send(Work::Stop);
        }
    }
    for owner in owners {
        let _ = owner.join();
    }
}
fn build_runtime(
    name: String,
    workers: usize,
    cpu: Option<usize>,
    stop: CancellationToken,
    owners: &mut Vec<thread::JoinHandle<()>>,
) -> Result<Handle, SystemError> {
    let (sender, receiver) = mpsc::sync_channel(1);
    let owner = thread::Builder::new()
        .name(format!("{name}-owner"))
        .spawn(move || {
            let built = std::panic::catch_unwind(|| -> std::io::Result<rt::Runtime> {
                if let Some(cpu) = cpu {
                    rt::affinity::pin_current(cpu)?;
                }
                if workers == 0 {
                    rt::control_runtime()
                } else {
                    rt::worker_runtime(&name, workers)
                }
            });
            match built {
                Ok(Ok(runtime)) => {
                    if sender.send(Ok(runtime.handle().clone())).is_ok() {
                        runtime.block_on(stop.cancelled());
                    }
                    drop(runtime);
                }
                Ok(Err(error)) => {
                    let _ = sender.send(Err(error.to_string()));
                }
                Err(_) => {
                    let _ = sender.send(Err("runtime construction panicked".into()));
                }
            }
        })
        .map_err(|e| SystemError::Runtime(e.to_string()))?;
    owners.push(owner);
    receiver
        .recv()
        .map_err(|e| SystemError::Runtime(e.to_string()))?
        .map_err(SystemError::Runtime)
}
