pub(crate) use paneru_engine::{
    assert_focused, assert_not_on_workspace, assert_on_workspace, assert_window_at,
    assert_window_size,
};
pub(crate) use paneru_engine::{commands, config, ecs, events, manager, platform, types, util};

// Keeps Clippy's allow-{unwrap,expect,panic}-in-tests active for suite helpers.
#[cfg(test)]
#[path = "suite"]
mod tests {
    pub(crate) use paneru_engine::test_support::*;

    mod column_moves;
    mod maximize;
    mod new_window_width;
    mod shared_edge;
    mod side_by_side;
    mod slide_ease;
    mod tabs;
    mod tiling;
    mod width;
}
