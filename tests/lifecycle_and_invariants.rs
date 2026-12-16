#![allow(
    clippy::needless_pass_by_value,
    reason = "Bevy system and test helper signatures are by-value by contract"
)]

pub(crate) use paneru_engine::{assert_focused, assert_on_workspace};
pub(crate) use paneru_engine::{
    commands, config, ecs, events, manager, platform, types, wait_for_unlock,
};

#[cfg(test)]
#[path = "suite"]
mod tests {
    pub(crate) use paneru_engine::test_support::*;

    mod app_quit;
    mod arch_invariants;
    mod launch;
    mod perf_budget;
    mod property_invariants;
    mod session_restore;
    mod window_writes;
}
