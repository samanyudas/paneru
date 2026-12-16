#![allow(
    clippy::needless_pass_by_value,
    reason = "Bevy system and test helper signatures are by-value by contract"
)]

pub(crate) use paneru_engine::{
    assert_focused, assert_not_on_workspace, assert_on_workspace, assert_window_at,
    assert_window_size,
};
pub(crate) use paneru_engine::{
    commands, config, ecs, errors, events, manager, platform, types, util,
};

#[cfg(test)]
#[path = "suite"]
mod tests {
    pub(crate) use paneru_engine::test_support::*;

    mod display;
    mod mission_control;
    mod next_display;
    mod reconnect;
    mod state;
    mod tabbed_display;
    mod virtual_workspaces;
}
