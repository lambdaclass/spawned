//! One generated scenario per input: the input fixes the operations, the
//! simulator seed and the scheduling strategy, so every execution replays.
#![no_main]

use libfuzzer_sys::fuzz_target;

// The start format: base operations, fault-injection steps and the
// unified-start generator.
fuzz_target!(|data: &[u8]| {
    if let Some(scenario) = spawned_fuzz::decode_start(data) {
        spawned_fuzz::fuzz_one(&scenario);
    }
});
