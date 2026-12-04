//! Unified start 9 (`IgnoreSkippedInCohort`): a OneForAll round that covers
//! an ignored Permanent child starts it again with the cohort. The second
//! child's factory returns `ChildStart::Ignore` for its first generation (bit 1: generations count from 1);
//! the first child then crashes, and the round must call the second
//! child's factory again (V2 `ignored_restarted_with_cohort`).

use spawned_fuzz::*;

fn worker(ignore_mask: u8) -> WorkerDef {
    WorkerDef {
        restart: 0,
        group: 0,
        fail_mask: 0,
        panic_mask: 0,
        hook_mask: 0,
        hooks: Hooks::default(),
        startup_timeout: 0,
        shutdown_timeout: 0,
        ignore_mask: Ext(ignore_mask),
        options: Ext(0),
    }
}

#[test]
fn ignored_child_restarted_with_cohort() {
    for strategy in [1, 2] {
        let scenario = Scenario {
            seed: 1,
            sched: Sched::Canonical,
            ops: vec![
                Step::Op(Op::NewSystem),
                Step::Op(Op::Supervisor(SupSpec {
                    system: 0,
                    policy: Policy {
                        strategy,
                        max_restarts: 5,
                        window: 30_000,
                        backoff: 0,
                        jitter: false,
                        stable: 0,
                    },
                    children: vec![ChildDef::Worker(worker(0)), ChildDef::Worker(worker(0b10))],
                })),
                Step::Op(Op::CrashChild {
                    sup: 0,
                    child: 0,
                    how: ChildCrash::Panic,
                }),
            ],
        };
        let run = execute(&scenario, None);
        assert!(
            run.failure.is_none(),
            "strategy {strategy}: {:?} {:?}",
            run.failure,
            run.details
        );
    }
}
