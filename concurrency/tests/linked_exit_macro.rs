//! Public #[actor] lifecycle wiring for trapped exits in both modes.
#[macro_use]
#[path = "support/deadline.rs"]
mod deadline;
use spawned_concurrency::{actor, Exit, ExitReason};

#[cfg(feature = "async")]
mod asynchronous {
    use super::*;
    use spawned_concurrency::tasks::{ActorStart, Context};
    struct Observer {
        seen: Option<tokio::sync::oneshot::Sender<Exit>>,
    }
    #[actor]
    impl Observer {
        #[started]
        async fn begin(&mut self, ctx: &Context<Self>) {
            ctx.trap_exit(true);
        }
        #[exit_received]
        async fn linked_exit(&mut self, event: Exit, ctx: &Context<Self>) {
            self.seen.take().unwrap().send(event).unwrap();
            ctx.stop();
        }
    }
    struct Failing;
    #[actor]
    impl Failing {
        #[started]
        async fn begin(&mut self, _: &Context<Self>) {
            panic!("linked startup failure");
        }
    }
    struct Cleans;
    #[actor]
    impl Cleans {
        #[stopped]
        async fn cleanup(&mut self, _: &Context<Self>) {}
    }
    /// `#[stopped]` sets `HAS_STOPPED`, which makes a skipped hook a warning.
    #[test]
    fn stopped_hook_sets_has_stopped() {
        const { assert!(<Cleans as spawned_concurrency::tasks::Actor>::HAS_STOPPED) };
        const { assert!(!<Observer as spawned_concurrency::tasks::Actor>::HAS_STOPPED) };
    }
    #[test]
    fn macro_receives_linked_exit() {
        spawned_rt::tasks::sim_test(|_| async {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let observer = Observer { seen: Some(tx) }.spawn();
            observer.context().trap_exit(true);
            let child = Failing.start_link(&observer.context()).actor_ref().unwrap();
            let event = spawned_rt::tasks::timeout(std::time::Duration::from_secs(2), rx)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(event.from, child.id());
            assert!(matches!(event.reason, ExitReason::Panic(_)));
            within!(child.wait_exit()).await;
            assert_eq!(within!(observer.wait_exit()).await, ExitReason::Normal);
        });
    }
}
mod synchronous {
    use super::*;
    use spawned_concurrency::threads::{ActorStart, Context, Handler, Init};
    struct Observer {
        seen: std::sync::mpsc::Sender<Exit>,
    }
    #[actor]
    impl Observer {
        #[started]
        fn begin(&mut self, ctx: &Context<Self>) {
            ctx.trap_exit(true);
        }
        #[exit_received]
        fn linked_exit(&mut self, event: Exit, ctx: &Context<Self>) {
            self.seen.send(event).unwrap();
            ctx.stop();
        }
    }
    // A failed start_link consumes the trapping parent's Exit (OTP), so the
    // child fails right after it is ready, in its continuation.
    struct Boom;
    impl spawned_concurrency::message::Message for Boom {
        type Result = ();
    }
    struct Failing;
    #[actor]
    impl Failing {
        #[started]
        fn begin(&mut self, _: &Context<Self>) -> Init<Self> {
            Init::continue_with(Boom)
        }
    }
    impl Handler<Boom> for Failing {
        fn handle(
            &mut self,
            _: Boom,
            _: spawned_concurrency::PendingReply<'_, ()>,
            _: &Context<Self>,
        ) {
            panic!("linked failure after start");
        }
    }
    #[test]
    fn macro_receives_linked_exit() {
        let (tx, rx) = std::sync::mpsc::channel();
        let observer = Observer { seen: tx }.spawn();
        observer.context().trap_exit(true);
        let child = Failing.start_link(&observer.context()).expect("start_link");
        let event = rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        assert_eq!(event.from, child.id());
        assert!(matches!(event.reason, ExitReason::Panic(_)));
        child.child_handle().wait_exit_blocking();
        assert_eq!(
            observer.child_handle().wait_exit_blocking(),
            ExitReason::Normal
        );
    }
}
