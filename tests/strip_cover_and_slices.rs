pub(crate) use paneru_engine::{commands, config, ecs, events, manager, platform, types};

// Keeps Clippy's allow-{unwrap,expect,panic}-in-tests active for suite helpers.
#[cfg(test)]
#[path = "suite"]
mod tests {
    pub(crate) use paneru_engine::test_support::*;

    mod slice_input;
    #[expect(
        clippy::disallowed_methods,
        reason = "integration tests wait on async slice photo threads"
    )]
    mod slice_photos;
    mod strip_cover;
}
