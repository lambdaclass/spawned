use spawned_concurrency::actor;
pub struct Worker;
#[actor(stall(kill_now = "3s"))]
impl Worker {}
fn main() {}
