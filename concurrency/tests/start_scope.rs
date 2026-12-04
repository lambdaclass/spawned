//! S8, scope ownership of linked children (docs/design/unified-start.md
//! 4.1; `Start.tla` `MCStartScope`). Each test fails when the guarantee it
//! names breaks: an owned child that outlives its parent's `Normal` exit, an
//! unowned one that does not, a generation that ends (its slot released)
//! before its owned members, a member the scope deadline does not kill.

#![cfg(all(feature = "async", not(spawned_sim)))] // real Tokio, real groups

use spawned_concurrency::message::Message;
use spawned_concurrency::system::ActorSystem;
use spawned_concurrency::tasks::{
    Actor, ActorRef, ActorStart, Backend, Context, Handler, StartOptions,
};
use spawned_concurrency::{Down, ExitReason, PendingReply, StartError};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(10);

/// Start a linked child from inside a turn and answer its handle.
struct Spawn;
impl Message for Spawn {
    type Result = Result<ActorRef<Node>, StartError>;
}

/// A parent, child or grandchild. `trap` makes it trap exits; `linger`
/// keeps its `stopped()` running for that long; `released` is set when its
/// `stopped()` ends.
#[derive(Default, Clone)]
struct Node {
    trap: bool,
    linger: Option<Duration>,
    released: Arc<AtomicBool>,
}

impl Actor for Node {
    async fn started(&mut self, ctx: &Context<Self>) {
        ctx.trap_exit(self.trap);
    }
    async fn stopped(&mut self, _: &Context<Self>) {
        if let Some(linger) = self.linger {
            tokio::time::sleep(linger).await;
        }
        self.released.store(true, Ordering::SeqCst);
    }
}

impl Handler<Spawn> for Node {
    async fn handle(
        &mut self,
        _: Spawn,
        reply: PendingReply<'_, Result<ActorRef<Node>, StartError>>,
        ctx: &Context<Self>,
    ) {
        reply.reply(Node::default().start_link(ctx).await);
    }
}

impl Handler<Down> for Node {
    async fn handle(&mut self, _: Down, reply: PendingReply<'_, ()>, _: &Context<Self>) {
        reply.reply(());
    }
}

async fn exit_of(actor: &ActorRef<Node>) -> ExitReason {
    tokio::time::timeout(LIMIT, actor.child_handle().wait_exit_async())
        .await
        .expect("the actor never exited")
}

/// S8 4.1 step 3: an owned linked child, which a `Normal` parent exit
/// alone would leave running (OTP link semantics), gets the scope's polite
/// `Shutdown` at the parent's publication.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_parent_exit_shuts_owned_children_down() {
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("scope-normal", 2).unwrap();
    let parent = Node::default().with_options(&group).start().await.unwrap();
    let child = Node::default().start_link(&parent.context()).await.unwrap();

    parent.child_handle().stop();
    assert_eq!(exit_of(&parent).await, ExitReason::Normal);
    assert_eq!(exit_of(&child).await, ExitReason::Shutdown(None));
    assert!(system.shutdown(LIMIT).await.complete);
}

/// S8: an abnormal parent exit reaches a non-trapping linked child as the
/// parent's reason; the polite `Shutdown` does not replace it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abnormal_parent_reason_is_not_replaced() {
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("scope-abnormal", 2).unwrap();
    let parent = Node::default().with_options(&group).start().await.unwrap();
    let child = Node::default().start_link(&parent.context()).await.unwrap();

    let why = ExitReason::shutdown_with("drained");
    parent.child_handle().stop_with_reason(why.clone());
    assert_eq!(exit_of(&child).await, why);
    assert!(system.shutdown(LIMIT).await.complete);
}

/// S8 "not owned": a `start_monitor` child, an unmanaged linked child and a
/// linked child in another system are linked or monitored only, as in OTP,
/// and outlive a `Normal` parent exit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unowned_children_survive_a_normal_parent_exit() {
    let system = ActorSystem::new().unwrap();
    let other = ActorSystem::new().unwrap();
    let group = system.async_group("scope-unowned", 4).unwrap();
    let foreign = other.async_group("scope-foreign", 2).unwrap();
    let parent = Node::default().with_options(&group).start().await.unwrap();
    let ctx = parent.context();

    let monitored = Node::default().start_monitor(&ctx).await.unwrap().0;
    let unmanaged = Node::default()
        .with_options(StartOptions::new().backend(Backend::Async))
        .start_link(&ctx)
        .await
        .unwrap();
    let elsewhere = Node::default()
        .with_options(&foreign)
        .start_link(&ctx)
        .await
        .unwrap();

    parent.child_handle().stop();
    exit_of(&parent).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    for (what, child) in [
        ("monitored", &monitored),
        ("unmanaged", &unmanaged),
        ("other system", &elsewhere),
    ] {
        assert!(child.child_handle().is_alive(), "{what} child was stopped");
        child.child_handle().stop();
        exit_of(child).await;
    }
    assert!(system.shutdown(LIMIT).await.complete);
    assert!(other.shutdown(LIMIT).await.complete);
}

/// S8 nested ownership: an owned child's own linked children are owned in
/// turn, so a `Normal` exit at the root ends three levels.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ownership_is_transitive() {
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("scope-three", 4).unwrap();
    let parent = Node::default().with_options(&group).start().await.unwrap();
    let child = parent.request(Spawn).await.unwrap().unwrap();
    let grandchild = child.request(Spawn).await.unwrap().unwrap();

    parent.child_handle().stop();
    assert_eq!(exit_of(&child).await, ExitReason::Shutdown(None));
    assert_eq!(exit_of(&grandchild).await, ExitReason::Shutdown(None));
    assert!(system.shutdown(LIMIT).await.complete);
}

/// S8 4.1 step 4 (`GenDoneMeansOwnedDone`, `ParentSlotHeld`): the parent's
/// generation, and with it its native slot, ends only once every owned
/// member has finished. In a thread group of two, a third actor fits only
/// after the lingering member's `stopped()` returned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generation_waits_for_owned_members() {
    let system = ActorSystem::new().unwrap();
    let group = system.thread_group("scope-slots", 2).unwrap();
    let parent = Node::default().with_options(&group).start().await.unwrap();
    let member = Node {
        trap: true,
        linger: Some(Duration::from_millis(500)),
        released: Arc::default(),
    };
    let released = member.released.clone();
    let child = member.start_link(&parent.context()).await.unwrap();

    parent.child_handle().stop();
    exit_of(&parent).await;
    // The parent is published; its member is still in stopped().
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!released.load(Ordering::SeqCst));
    assert!(matches!(
        Node::default().with_options(&group).start().await,
        Err(StartError::Capacity)
    ));

    assert_eq!(exit_of(&child).await, ExitReason::Shutdown(None));
    assert!(released.load(Ordering::SeqCst));
    let until = tokio::time::Instant::now() + LIMIT;
    let next = loop {
        match Node::default().with_options(&group).start().await {
            Err(StartError::Capacity) if tokio::time::Instant::now() < until => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            other => break other,
        }
    };
    let next = next.expect("both slots came back once the generation ended");
    next.child_handle().stop();
    exit_of(&next).await;
    assert!(system.shutdown(LIMIT).await.complete);
}

/// S8 deadlines (`DeadlineKillsAllOwned`): from the parent's exit begin, at
/// its `shutdown_timeout` (5 s unmanaged default), every live member is
/// killed, exiting ones included; a kill during `stopped()` lets the hook
/// finish (L3) and the final reason is `Killed`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scope_deadline_kills_a_lingering_member() {
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("scope-deadline", 2).unwrap();
    let parent = Node::default().with_options(&group).start().await.unwrap();
    let child = Node {
        trap: true,
        linger: Some(Duration::from_secs(7)),
        released: Arc::default(),
    }
    .start_link(&parent.context())
    .await
    .unwrap();

    let began = tokio::time::Instant::now();
    parent.child_handle().stop();
    let reason = tokio::time::timeout(
        Duration::from_secs(20),
        child.child_handle().wait_exit_async(),
    )
    .await
    .expect("the member never exited");
    assert_eq!(reason, ExitReason::Killed);
    assert!(
        began.elapsed() >= Duration::from_secs(5),
        "killed before the deadline"
    );
    assert!(system.shutdown(LIMIT).await.complete);
}

/// Start a linked child with this configuration from inside a turn.
struct SpawnNode(Node);
impl Message for SpawnNode {
    type Result = Result<ActorRef<Node>, StartError>;
}
impl Handler<SpawnNode> for Node {
    async fn handle(
        &mut self,
        msg: SpawnNode,
        reply: PendingReply<'_, Result<ActorRef<Node>, StartError>>,
        ctx: &Context<Self>,
    ) {
        reply.reply(msg.0.start_link(ctx).await);
    }
}

/// Keep the actor in one turn for this long.
struct Busy(Duration);
impl Message for Busy {
    type Result = ();
}
impl Handler<Busy> for Node {
    async fn handle(&mut self, msg: Busy, reply: PendingReply<'_, ()>, _: &Context<Self>) {
        reply.reply(());
        tokio::time::sleep(msg.0).await;
    }
}

/// S8 transitivity through a published intermediate (Codex review of 0.9,
/// item 11). The middle actor traps exits and is busy when the root exits,
/// so its exit, and its own scope deadline, begin about 3 s after the
/// root's; it then publishes at once. The grandchild traps exits, is busy
/// in a turn until about 6 s, and would then run a 30 s `stopped()`. The
/// root's deadline (5 s) must reach it through the middle's scope although
/// the middle has exited: the kill then ends it when its turn returns,
/// skipping `stopped()`. Reached only through the middle's own deadline
/// (8 s), the kill would come after `stopped()` began, which it cannot
/// preempt.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn root_deadline_reaches_through_a_published_middle() {
    let system = ActorSystem::new().unwrap();
    let group = system.async_group("scope-transitive", 4).unwrap();
    let root = Node::default().with_options(&group).start().await.unwrap();
    let middle = root
        .request(SpawnNode(Node {
            trap: true,
            ..Node::default()
        }))
        .await
        .unwrap()
        .unwrap();
    let released = Arc::new(AtomicBool::new(false));
    let grandchild = middle
        .request(SpawnNode(Node {
            trap: true,
            linger: Some(Duration::from_secs(30)),
            released: released.clone(),
        }))
        .await
        .unwrap()
        .unwrap();
    grandchild
        .request(Busy(Duration::from_secs(6)))
        .await
        .unwrap();
    middle.request(Busy(Duration::from_secs(3))).await.unwrap();

    let began = std::time::Instant::now();
    root.child_handle().stop();
    assert_eq!(exit_of(&middle).await, ExitReason::Shutdown(None));
    assert_eq!(exit_of(&grandchild).await, ExitReason::Killed);
    let elapsed = began.elapsed();
    assert!(
        elapsed < Duration::from_secs(8),
        "the root's deadline did not reach the grandchild: {elapsed:?}"
    );
    assert!(!released.load(Ordering::SeqCst), "stopped() ran");
    assert!(system.shutdown(LIMIT).await.complete);
}
