// `stall(kill_after = ...)` sets the type's fenced-kill limit: a duration or
// `"off"`, alone or with the other limits (an empty `#[actor]` block infers
// the native runtime).
use spawned_concurrency::actor;
use spawned_concurrency::threads::Actor;

pub struct Killable;
#[actor(stall(kill_after = "30s"))]
impl Killable {}

pub struct NeverKilled;
#[actor(stall(long_turn = "3s", kill_after = "off", long_mailbox = (50, 5)))]
impl NeverKilled {}

fn main() {
    let _ = <Killable as Actor>::STALL;
    let _ = <NeverKilled as Actor>::STALL;
}
