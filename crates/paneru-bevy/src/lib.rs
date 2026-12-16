//! Minimal facade over the Bevy sub-crates Paneru actually uses.
//!
//! Depending on these crates directly instead of the umbrella `bevy` crate
//! avoids compiling unused game-engine crates (`bevy_shape`, `bevy_transform`,
//! `bevy_input`, `bevy_reflect`, `bevy_diagnostic`, `bevy_internal`, etc.)
//! while preserving existing `bevy::*` import paths.

pub use bevy_app as app;
pub use bevy_ecs as ecs;
pub use bevy_math as math;
pub use bevy_platform as platform;
pub use bevy_tasks as tasks;
pub use bevy_time as time;

/// Equivalent to `bevy::MinimalPlugins` without pulling in `bevy_internal` or `bevy_diagnostic`.
pub struct MinimalPlugins;

impl bevy_app::PluginGroup for MinimalPlugins {
    fn build(self) -> bevy_app::PluginGroupBuilder {
        bevy_app::PluginGroupBuilder::start::<Self>()
            .add(bevy_app::TaskPoolPlugin::default())
            .add(bevy_time::TimePlugin)
            .add(bevy_app::ScheduleRunnerPlugin::default())
    }
}

pub mod prelude {
    pub use crate::MinimalPlugins;
    pub use bevy_app::prelude::*;
    pub use bevy_ecs::prelude::*;
    pub use bevy_math::prelude::*;
    pub use bevy_time::prelude::*;

    /// Equivalent to `bevy::prelude::default`.
    #[inline]
    #[must_use]
    pub fn default<T: Default>() -> T {
        T::default()
    }
}

#[cfg(test)]
mod tests {
    use super::prelude::*;

    #[test]
    fn facade_exposes_i64_casts_and_default_helper() {
        assert_eq!(
            IVec2::new(3, -4).as_i64vec2(),
            crate::math::I64Vec2::new(3, -4)
        );
        assert_eq!(default::<i32>(), 0);
    }
}
