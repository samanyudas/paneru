pub(crate) use paneru_engine::{
    assert_focused, assert_not_on_workspace, assert_on_workspace, assert_window_at,
    assert_window_size,
};
pub(crate) use paneru_engine::{
    commands, config, ecs, errors, events, manager, platform, types, util,
};

// Keeps Clippy's allow-{unwrap,expect,panic}-in-tests active for suite helpers.
#[cfg(test)]
#[path = "suite"]
mod tests {
    pub(crate) use paneru_engine::test_support::*;

    mod desktop_focus;
    mod desktop_rules;
    mod desktops_after_replug;
    mod desktops_after_restart;
    mod display;
    mod full_screen_desktops;
    mod mission_control;
    mod next_display;
    mod overview;
    mod overview_bar;
    mod overview_full_screen;
    mod overview_pictures;
    mod parking;
    mod reconnect;
    mod state;
    mod tabbed_display;
    mod virtual_workspaces;
    mod ways_out;
}
