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

/// Deterministic `SplitMix64` PRNG shared by randomized tests.
#[derive(Clone, Debug)]
pub struct SplitMix64(u64);

impl SplitMix64 {
    pub const fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn bool(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }

    pub fn usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        usize::try_from(self.next_u64() % u64::try_from(bound).unwrap()).unwrap()
    }

    pub fn range_i32(&mut self, lo: i32, hi: i32) -> i32 {
        let span = u64::try_from(i64::from(hi) - i64::from(lo) + 1).unwrap();
        lo + i32::try_from(self.next_u64() % span).unwrap()
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.usize(items.len())]
    }
}

/// Delta-shrinks a failing sequence of actions to a smaller failing subsequence.
pub fn shrink_sequence<A: Clone>(
    initial: &[A],
    mut fails: impl FnMut(&[A]) -> Option<String>,
) -> (Vec<A>, String) {
    let mut best = initial.to_vec();
    let mut reason = fails(&best).unwrap_or_default();
    let mut changed = true;
    while changed && best.len() > 1 {
        changed = false;
        for remove_idx in 0..best.len() {
            let mut candidate = best.clone();
            candidate.remove(remove_idx);
            if let Some(msg) = fails(&candidate) {
                best = candidate;
                reason = msg;
                changed = true;
                break;
            }
        }
    }
    (best, reason)
}
