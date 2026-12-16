pub(crate) use paneru_engine::assert_focused;
#[cfg(feature = "lua")]
pub(crate) use paneru_engine::types;
pub(crate) use paneru_engine::{commands, config, ecs, events, manager, platform, util};

// Keeps Clippy's allow-{unwrap,expect,panic}-in-tests active for suite helpers.
#[cfg(test)]
#[path = "suite"]
mod tests {
    pub(crate) use paneru_engine::test_support::*;

    mod consume_expel;
    mod drag;
    mod stacks;
}
