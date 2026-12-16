#![allow(
    clippy::needless_pass_by_value,
    reason = "Bevy system and test helper signatures are by-value by contract"
)]

pub(crate) use paneru_engine::{commands, config, ecs, events, manager, platform, types};

#[cfg(test)]
#[path = "suite"]
mod tests {
    pub(crate) use paneru_engine::test_support::*;

    mod slice_input;
    mod slice_photos;
    mod strip_cover;
}
