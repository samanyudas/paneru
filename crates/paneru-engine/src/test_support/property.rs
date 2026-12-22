//! Seed and budget settings shared by every randomized `prop_*` test.
//!
//! Pull requests run the defaults, so their results are repeatable.
//! Nightly CI raises the budget and moves the first seed, so each night tries new sequences.
//! To replay a nightly failure, set both variables to the values the run printed.

use std::ops::Range;

fn setting(name: &str) -> Option<u64> {
    let raw = std::env::var(name).ok()?;
    match raw.parse() {
        Ok(value) => Some(value),
        // A typo must not quietly fall back to the pull-request budget or seeds.
        Err(err) => panic!("{name}={raw:?} is not a whole number: {err}"),
    }
}

/// Multiplies the number of cases (`PANERU_PROP_MULTIPLIER`, 1 to 100, default 1).
pub fn prop_multiplier() -> u64 {
    setting("PANERU_PROP_MULTIPLIER").map_or(1, |value| value.clamp(1, 100))
}

/// The first seed (`PANERU_PROP_SEED`, default 0).
///
/// Tests that draw every case from one random stream mix it into that stream's fixed key.
pub fn prop_seed() -> u64 {
    setting("PANERU_PROP_SEED").unwrap_or(0)
}

/// The seeds of a test that starts a new random stream for each seed.
pub fn prop_seeds(count: u64) -> Range<u64> {
    let first = prop_seed();
    first..first + count * prop_multiplier()
}
