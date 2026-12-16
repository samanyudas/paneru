#![no_main]

use libfuzzer_sys::fuzz_target;
use paneru_types::types::state::{QueryState, StateEvent};
use paneru_types::types::wire::{Request, Response};

fuzz_target!(|data: &[u8]| {
    let _ = rmp_serde::from_slice::<Request>(data);
    let _ = rmp_serde::from_slice::<Response>(data);
    let _ = serde_json::from_slice::<QueryState>(data);
    let _ = serde_json::from_slice::<StateEvent>(data);
});
