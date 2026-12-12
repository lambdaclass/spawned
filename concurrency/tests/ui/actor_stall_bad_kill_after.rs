use spawned_concurrency::actor;
pub struct Worker;
#[actor(stall(kill_after = "soon"))]
impl Worker {}
fn main() {}
