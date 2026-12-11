use spawned_concurrency::actor;
pub struct Worker;
#[actor(stall(long_mailbox = (5, 50)))]
impl Worker {}
fn main() {}
