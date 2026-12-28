pub(crate) use paneru_engine::{
    assert_focused, assert_on_workspace, assert_window_at, assert_window_size,
};
pub(crate) use paneru_engine::{
    commands, config, ecs, events, manager, pasteboard, platform, util,
};

// Keeps Clippy's allow-{unwrap,expect,panic}-in-tests active for suite helpers.
#[cfg(test)]
#[path = "suite"]
mod tests {
    pub(crate) use paneru_engine::test_support::*;

    mod crossing_focus;
    mod interaction;
    mod mouse_focus;
    mod mouse_warp;
    mod overview;
    mod pacing;
    mod settling;
}
