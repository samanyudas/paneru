#![allow(
    clippy::needless_pass_by_value,
    reason = "Bevy system and test helper signatures are by-value by contract"
)]

pub(crate) use paneru_engine::assert_focused;
#[cfg(feature = "lua")]
pub(crate) use paneru_engine::types;
pub(crate) use paneru_engine::{commands, config, ecs, events, manager, platform, util};

#[cfg(test)]
#[path = "suite"]
mod tests {
    pub(crate) use paneru_engine::test_support::*;

    mod consume_expel;
    mod drag;
    mod stacks;
}
