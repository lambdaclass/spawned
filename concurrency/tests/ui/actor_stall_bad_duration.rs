use spawned_concurrency::actor;
pub struct Worker;
#[actor(stall(long_turn = "3h"))]
impl Worker {}
fn main() {}
