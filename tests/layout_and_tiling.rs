#![allow(
    clippy::needless_pass_by_value,
    reason = "Bevy system and test helper signatures are by-value by contract"
)]

pub(crate) use paneru_engine::{assert_focused, assert_window_at, assert_window_size};
pub(crate) use paneru_engine::{commands, config, ecs, events, manager, platform, types, util};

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
}
