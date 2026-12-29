pub(crate) use paneru_engine::{assert_focused, assert_on_workspace};
pub(crate) use paneru_engine::{
    commands, config, ecs, events, manager, platform, types, wait_for_unlock,
};

// Keeps Clippy's allow-{unwrap,expect,panic}-in-tests active for suite helpers.
#[cfg(test)]
#[path = "suite"]
mod tests {
    pub(crate) use paneru_engine::test_support::*;

    mod app_quit;
    mod arch_invariants;
    mod fault_property_invariants;
    mod launch;
    mod perf_budget;
    mod property_invariants;
    mod scroll_property_invariants;
    mod session_restore;
    mod window_conflict;
    #[expect(
        clippy::disallowed_methods,
        reason = "integration tests wait on async window writer threads"
    )]
    mod window_writes;
}
