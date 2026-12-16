#![allow(
    clippy::needless_pass_by_value,
    reason = "Bevy system and test helper signatures are by-value by contract"
)]

pub(crate) use paneru_engine::{assert_focused, assert_window_at, assert_window_size};
pub(crate) use paneru_engine::{
    commands, config, ecs, events, manager, pasteboard, platform, util,
};

#[cfg(test)]
#[path = "suite"]
mod tests {
    pub(crate) use paneru_engine::test_support::*;

    mod crossing_focus;
    mod interaction;
    mod mouse_focus;
    mod mouse_warp;
    mod pacing;
    mod settling;
}
