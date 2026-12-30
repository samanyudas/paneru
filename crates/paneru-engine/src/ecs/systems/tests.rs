mod frame_commit_tests {
    use std::sync::{Arc, Mutex};

    use bevy::{ecs::system::RunSystemOnce, prelude::*};

    use crate::ecs::layout::LayoutStrip;
    use crate::ecs::{ActiveDisplayMarker, ActiveWorkspaceMarker, Bounds, Position, WidthRatio};
    use crate::manager::window_writer::{PendingWrite, WriteSink, apply};
    use crate::manager::{Display, MockWindowApi, Origin, Size, Window};

    /// A window whose app limits each size it is given.
    struct Constrained<F> {
        frame: Arc<Mutex<IRect>>,
        constrain: F,
    }

    impl<F: Fn(IRect, Size) -> Size + Send + 'static> WriteSink for Constrained<F> {
        type Window = ();

        fn set_position(&mut self, (): &(), origin: Origin) {
            let mut frame = self.frame.lock().unwrap();
            *frame = IRect::from_corners(origin, origin + frame.size());
        }

        fn set_size(&mut self, (): &(), size: Size) {
            let mut frame = self.frame.lock().unwrap();
            frame.max = frame.min + (self.constrain)(*frame, size);
        }

        fn read_frame(&mut self, (): &()) -> Option<IRect> {
            Some(*self.frame.lock().unwrap())
        }

        fn raise(&mut self, _window: &()) {}

        fn finish(&mut self) {}
    }

    /// Commits `target` to a window at `initial` whose app limits sizes with
    /// `constrain`, through the same write sequence `WindowOS` uses.
    fn commit_with_resize_constraint(
        initial: IRect,
        target: IRect,
        constrain: impl Fn(IRect, Size) -> Size + Send + Sync + Clone + 'static,
    ) -> IRect {
        bevy::tasks::ComputeTaskPool::get_or_init(bevy::tasks::TaskPool::default);
        let native_frame = Arc::new(Mutex::new(initial));
        let mut window = MockWindowApi::new();
        let placed = Arc::clone(&native_frame);
        window.expect_place().times(1).returning(move |to| {
            let mut app = Constrained {
                frame: Arc::clone(&placed),
                constrain: constrain.clone(),
            };
            let from = *placed.lock().unwrap();
            apply(
                &mut app,
                &PendingWrite {
                    window: (),
                    from,
                    to,
                    position: true,
                    size: true,
                    size_limited: Arc::default(),
                    move_first: false,
                },
            );
        });

        let mut world = World::new();
        world.spawn((
            Display::new(1, IRect::new(0, 30, 2560, 1440), 30),
            ActiveDisplayMarker,
        ));
        world.spawn((LayoutStrip::new(1, 0), ActiveWorkspaceMarker));
        world.spawn((
            Window::new(Box::new(window)),
            Position(target.min),
            Bounds(target.size()),
            WidthRatio(0.25),
        ));
        world
            .run_system_once(super::super::commit_window_frame)
            .unwrap();
        *native_frame.lock().unwrap()
    }

    #[test]
    fn frame_commit_shrinks_a_full_height_sibling_into_the_lower_stack_slot() {
        let target = IRect::new(640, 735, 1280, 1440);
        let actual = commit_with_resize_constraint(
            IRect::new(640, 30, 1280, 1440),
            target,
            |frame, mut size| {
                // Native AX accepted the request but returned height 775 after
                // the full-height sibling had moved below the display edge.
                if frame.max.y > 1440 && size.y < frame.height() {
                    size.y = size.y.max(775);
                }
                size
            },
        );
        assert_eq!(actual, target);
    }

    #[test]
    fn frame_commit_grows_at_the_target_position_when_the_old_position_limits_height() {
        let target = IRect::new(640, 30, 1280, 1440);
        let actual = commit_with_resize_constraint(
            IRect::new(640, 735, 1280, 1440),
            target,
            |frame, mut size| {
                size.y = size.y.min(1440 - frame.min.y);
                size
            },
        );
        assert_eq!(actual, target);
    }

    #[test]
    fn frame_commit_shrinks_height_and_grows_width_across_opposing_origin_constraints() {
        let target = IRect::new(1280, 735, 2560, 1440);
        let actual = commit_with_resize_constraint(
            IRect::new(1920, 30, 2560, 1440),
            target,
            |frame, mut size| {
                size.x = size.x.min(2560 - frame.min.x);
                if frame.max.y > 1440 && size.y < frame.height() {
                    size.y = size.y.max(775);
                }
                size
            },
        );
        assert_eq!(actual, target);
    }
}

mod startup_tests {
    use std::sync::mpsc::channel;

    use bevy::prelude::*;

    use super::super::gather_initial_processes;
    use crate::config::Config;
    use crate::events::Event;

    /// Ctrl-C or the parent's exit can arrive while startup gathers processes.
    /// The engine must still exit, and the frame that runs first must have the
    /// `Config` that `setup_bevy_app` inserts.
    #[test]
    fn an_exit_during_startup_exits_without_a_panic() {
        let (sender, receiver) = channel();
        sender.send(Event::Exit).expect("send exit");
        sender.send(Event::ProcessesLoaded).expect("send loaded");

        let mut app = App::new();
        app.insert_resource(Config::defaults().expect("defaults should parse"));
        app.insert_non_send(receiver);
        app.add_systems(Startup, gather_initial_processes);
        app.add_systems(Update, |_: Res<Config>| {});
        app.update();

        assert_eq!(app.should_exit(), Some(AppExit::Success));
    }
}

mod animation_step_tests {
    use super::super::animation::animation_step;

    fn assert_secs(got: f64, want: f64) {
        assert!(
            (got - want).abs() < 1e-9,
            "stepped {got} s, expected {want} s"
        );
    }

    #[test]
    fn the_pass_that_starts_a_move_counts_one_frame_of_its_idle_sleep() {
        assert_secs(animation_step(0.5, false), 0.016);
    }

    #[test]
    fn a_pass_mid_slide_counts_its_whole_time_up_to_a_30fps_tick() {
        assert_secs(animation_step(0.005, true), 0.005);
        assert_secs(animation_step(0.025, true), 0.025);
        assert_secs(animation_step(0.5, true), 1.0 / 30.0);
    }

    #[test]
    fn paced_animation_step_holds_sub_interval_echoes_and_steps_new_motions_immediately() {
        use super::super::animation::AnimationStep;
        use std::time::Duration;

        let mut step = AnimationStep::paced(Duration::from_millis(8));
        // Starting from idle always steps immediately with <= 16ms first-frame slice.
        step.advance(0.5, false);
        assert!(step.is_ready());
        assert_secs(step.secs(), 0.016);
        assert_eq!(step.remaining_until_next_ms(), Some(8));

        // Sub-interval AX echo (2 ms later) holds already-running motions,
        // reports remaining 6 ms wait, but still lets newly-added motions start immediately.
        step.advance(0.002, true);
        assert!(!step.is_ready());
        assert_eq!(step.step_for_motion(false), None);
        assert_secs(step.step_for_motion(true).unwrap(), 0.016);
        assert_eq!(step.remaining_until_next_ms(), Some(6));

        // Another 2 ms later (4 ms accumulated): still held, 4 ms remaining.
        step.advance(0.002, true);
        assert!(!step.is_ready());
        assert_eq!(step.remaining_until_next_ms(), Some(4));

        // Reaching 8 ms total advances with the full accumulated 8 ms delta and resets remainder.
        step.advance(0.004, true);
        assert!(step.is_ready());
        assert_secs(step.step_for_motion(false).unwrap(), 0.008);
        assert_eq!(step.remaining_until_next_ms(), Some(8));
    }

    #[test]
    fn sub_interval_passes_hold_slide_and_position_eases() {
        use std::time::Duration;

        use bevy::ecs::schedule::Schedule;
        use bevy::math::{IRect, IVec2};
        use bevy::prelude::*;
        use bevy::time::Time;

        use super::super::animation::{
            AnimationStep, animate_entities, animate_resize_entities, ease_step,
        };
        use crate::config::{Config, MainOptions};
        use crate::ecs::ease::{PositionEase, SizeEase, SlideEase};
        use crate::ecs::shared_edge::{EdgeSlice, Hold, Slide, step_slides};
        use crate::ecs::{Bounds, Position, PresentedOrigin, RepositionMarker, ResizeMarker};
        use crate::manager::{Margins, MockWindowApi, Window};

        let config: Config = (
            MainOptions {
                animation_speed: Some(14.0),
                ..MainOptions::default()
            },
            vec![],
        )
            .into();

        let mut world = World::new();
        world.insert_resource(config);
        world.insert_resource(Time::<()>::default());
        let mut step = AnimationStep::paced(Duration::from_millis(8));
        step.advance(0.016, false);
        world.insert_resource(step);

        let display_entity = world.spawn_empty().id();
        let own = IRect::new(0, 0, 1200, 800);
        let slice = EdgeSlice::new(IRect::new(1100, 0, 1700, 800), own, display_entity)
            .expect("edge slice overlaps display");
        let hold = Hold::of(slice, Margins::default());

        let mut mock_window = MockWindowApi::new();
        mock_window.expect_id().return_const(1);
        let slide_entity = world
            .spawn((
                Window::new(Box::new(mock_window)),
                Slide::Moving {
                    at: IVec2::new(1100, 0),
                    from: hold,
                },
                PresentedOrigin(IVec2::new(100, 0)),
                SlideEase::default(),
            ))
            .id();

        let move_entity = world
            .spawn((
                Position(IVec2::new(0, 0)),
                RepositionMarker(IVec2::new(1000, 0)),
                PositionEase::default(),
                Bounds(IVec2::new(400, 800)),
                ResizeMarker(IVec2::new(800, 800)),
                SizeEase::default(),
            ))
            .id();

        let mut schedule = Schedule::default();
        schedule.add_systems((step_slides, animate_entities, animate_resize_entities));

        // Ready pass advances all three eases.
        world
            .resource_mut::<Time>()
            .advance_by(Duration::from_millis(16));
        schedule.run(&mut world);

        let first_slide_t = world.get::<SlideEase>(slide_entity).unwrap().0.t();
        let first_pos_t = world.get::<PositionEase>(move_entity).unwrap().0.t();
        let first_size_t = world.get::<SizeEase>(move_entity).unwrap().0.t();
        assert!(first_slide_t > 0.0, "ready pass must step SlideEase");
        assert!(first_pos_t > 0.0, "ready pass must step PositionEase");
        assert!(first_size_t > 0.0, "ready pass must step SizeEase");

        let (photo_after_first, _) =
            ease_step(IVec2::new(1100, 0), IVec2::new(100, 0), first_slide_t);
        let pos_after_first = world.get::<Position>(move_entity).unwrap().0;
        let bounds_after_first = world.get::<Bounds>(move_entity).unwrap().0;

        // Three consecutive sub-interval (2 ms) passes must hold every ease at t = 0
        // so downstream systems (slide_photos, pacing) do not re-apply the prior step.
        for _ in 0..3 {
            world
                .resource_mut::<Time>()
                .advance_by(Duration::from_millis(2));
            world.resource_mut::<AnimationStep>().advance(0.002, true);
            assert!(!world.resource::<AnimationStep>().is_ready());
            schedule.run(&mut world);

            let slide_t = world.get::<SlideEase>(slide_entity).unwrap().0.t();
            let pos_t = world.get::<PositionEase>(move_entity).unwrap().0.t();
            let size_t = world.get::<SizeEase>(move_entity).unwrap().0.t();
            assert_eq!(slide_t, 0.0, "skipped pass must hold SlideEase");
            assert_eq!(pos_t, 0.0, "skipped pass must hold PositionEase");
            assert_eq!(size_t, 0.0, "skipped pass must hold SizeEase");

            let (photo_now, _) = ease_step(photo_after_first, IVec2::new(100, 0), slide_t);
            assert_eq!(
                photo_now, photo_after_first,
                "photo must not advance on sub-interval passes"
            );
            assert_eq!(
                world.get::<Position>(move_entity).unwrap().0,
                pos_after_first
            );
            assert_eq!(
                world.get::<Bounds>(move_entity).unwrap().0,
                bounds_after_first
            );
        }
    }
}

mod flash_tests {
    use std::time::Duration;

    use super::super::flash_opacity;

    #[test]
    fn a_flash_message_stays_opaque_until_its_fade() {
        assert!((flash_opacity(Duration::from_millis(2000)) - 1.0).abs() < f32::EPSILON);
        assert!((flash_opacity(Duration::from_millis(300)) - 1.0).abs() < f32::EPSILON);
        assert!((flash_opacity(Duration::from_millis(150)) - 0.5).abs() < 1e-6);
        assert!(flash_opacity(Duration::ZERO).abs() < f32::EPSILON);
    }
}

#[cfg(feature = "lua")]
mod lua_frame_commit_tests {
    use bevy::prelude::*;

    #[test]
    fn frame_commit_preserves_position_only_windows_without_an_active_display() {
        use crate::ecs::Position;
        use crate::manager::Origin;
        use bevy::ecs::system::RunSystemOnce;
        let mut harness = crate::tests::TestHarness::new().with_windows(1);
        harness.settle();
        let window = harness.mock_state.create_window(0);
        let mut world = World::new();
        world.spawn((window, Position(Origin::new(80, 90))));
        world
            .run_system_once(super::super::commit_window_frame)
            .unwrap();
        assert_eq!(
            harness.mock_state.create_window(0).frame().min,
            Origin::new(80, 90)
        );
    }

    #[test]
    fn frame_commit_preserves_bounds_only_windows_with_size_metadata() {
        use crate::ecs::{Bounds, Position, WidthRatio};
        use bevy::ecs::system::RunSystemOnce;
        let mut harness = crate::tests::TestHarness::new().with_windows(1);
        harness.settle();
        let entity = crate::tests::find_window_entity(0, harness.world());
        let initial_share = harness.world().get::<WidthRatio>(entity).unwrap().0;
        harness.world().entity_mut(entity).remove::<Position>();
        harness.world().get_mut::<Bounds>(entity).unwrap().0.x = 700;
        harness
            .world()
            .run_system_once(super::super::commit_window_frame)
            .unwrap();
        assert_eq!(harness.mock_state.create_window(0).frame().width(), 700);
        assert!(
            (harness.world().get::<WidthRatio>(entity).unwrap().0 - initial_share).abs()
                < f64::EPSILON
        );
    }
}

mod pump_timeout_tests {
    use super::super::{
        LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS, LOOP_MAX_TIMEOUT_LOWPOWER_MS, LOOP_MAX_TIMEOUT_MS,
        LOOP_TIMEOUT_STEP, next_pump_timeout,
    };

    /// Quiet passes from a reset until the timeout sits at `limit`.
    fn passes_to_reach(limit: u32) -> usize {
        let mut timeout = LOOP_TIMEOUT_STEP;
        let mut passes = 0;
        while timeout < limit {
            timeout = next_pump_timeout(timeout, limit);
            passes += 1;
            assert!(passes < 100, "timeout never reached {limit}");
        }
        passes
    }

    #[test]
    fn reaches_the_idle_cap_within_a_couple_of_seconds() {
        assert_eq!(passes_to_reach(LOOP_MAX_TIMEOUT_MS), 16);
        let mut timeout = LOOP_TIMEOUT_STEP;
        let mut waited = 0;
        while timeout < LOOP_MAX_TIMEOUT_MS {
            waited += timeout;
            timeout = next_pump_timeout(timeout, LOOP_MAX_TIMEOUT_MS);
        }
        assert!(waited < 2000, "took {waited} ms to reach the cap");
    }

    #[test]
    fn reaches_the_low_power_cap() {
        assert!(passes_to_reach(LOOP_MAX_TIMEOUT_LOWPOWER_MS) < 25);
    }

    #[test]
    fn holds_at_the_cap() {
        assert_eq!(
            next_pump_timeout(LOOP_MAX_TIMEOUT_MS, LOOP_MAX_TIMEOUT_MS),
            LOOP_MAX_TIMEOUT_MS
        );
    }

    #[test]
    fn clamps_to_a_lower_limit_when_a_frame_starts() {
        assert_eq!(
            next_pump_timeout(LOOP_MAX_TIMEOUT_MS, LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS),
            LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS
        );
    }

    #[test]
    fn always_grows_by_at_least_one_step_below_the_cap() {
        for timeout in 0..LOOP_MAX_TIMEOUT_MS {
            assert!(next_pump_timeout(timeout, LOOP_MAX_TIMEOUT_MS) > timeout);
        }
    }

    /// The wait after a quiet stretch stays a bounded fraction of the time
    /// already spent idle, so a timer armed by the event that reset the pump
    /// fires at most about half its delay late.
    #[test]
    fn wait_stays_proportional_to_idle_time() {
        let mut timeout = LOOP_TIMEOUT_STEP;
        let mut idle = 0;
        while timeout < LOOP_MAX_TIMEOUT_MS {
            idle += timeout;
            timeout = next_pump_timeout(timeout, LOOP_MAX_TIMEOUT_MS);
            if idle >= 10 {
                assert!(timeout <= idle, "waiting {timeout} ms after {idle} ms idle");
            }
        }
    }

    #[test]
    fn cocoa_wait_is_bounded_by_trust_check_interval_in_low_power_mode() {
        use super::super::{AX_TRUST_CHECK_INTERVAL, cocoa_wait_timeout_secs};
        use std::time::{Duration, Instant};

        let now = Instant::now();
        // Before the first trust check, do not block.
        assert!(cocoa_wait_timeout_secs(LOOP_MAX_TIMEOUT_LOWPOWER_MS, None, now).abs() < 1e-9);
        // Right after a trust check, low-power backoff (2000ms) is capped at AX_TRUST_CHECK_INTERVAL (500ms).
        let capped = cocoa_wait_timeout_secs(LOOP_MAX_TIMEOUT_LOWPOWER_MS, Some(now), now);
        assert!((capped - AX_TRUST_CHECK_INTERVAL.as_secs_f64()).abs() < 1e-9);
        // Halfway through the interval, only the remaining window is waited.
        let half = cocoa_wait_timeout_secs(
            LOOP_MAX_TIMEOUT_LOWPOWER_MS,
            Some(now),
            now + Duration::from_millis(300),
        );
        assert!((half - 0.2).abs() < 1e-9);
        // Short active timeouts stay untouched.
        let active = cocoa_wait_timeout_secs(16, Some(now), now);
        assert!((active - 0.016).abs() < 1e-9);
    }

    #[test]
    fn active_wait_timeout_honors_undrained_backlog_during_active_animation() {
        use std::time::Duration;

        use super::super::active_wait_timeout_ms;
        use super::super::animation::AnimationStep;

        let mut step = AnimationStep::paced(Duration::from_millis(8));
        step.advance(0.016, false);
        step.advance(0.002, true);
        assert_eq!(step.remaining_until_next_ms(), Some(6));

        // Drained pass during an active animation waits for the next paced frame.
        assert_eq!(
            active_wait_timeout_ms(true, Some(&step), LOOP_TIMEOUT_STEP, false),
            6
        );
        // Undrained backlog during an active animation keeps the 1 ms fast path.
        assert_eq!(
            active_wait_timeout_ms(true, Some(&step), LOOP_TIMEOUT_STEP, true),
            LOOP_TIMEOUT_STEP
        );
        // Idle passes always use the backoff fallback.
        assert_eq!(active_wait_timeout_ms(false, Some(&step), 40, false), 40);
    }

    #[test]
    fn add_existing_process_removes_marker_when_new_application_fails() {
        use bevy::ecs::schedule::Schedule;
        use bevy::ecs::world::World;

        use crate::ecs::systems::add_existing_process;
        use crate::ecs::{BProcess, ExistingMarker};
        use crate::errors::Error;
        use crate::manager::{MockProcessApi, MockWindowManagerApi, WindowManager};

        let mut wm = MockWindowManagerApi::new();
        wm.expect_new_application()
            .once()
            .returning(|_| Err(Error::InvalidInput("process exited".to_string())));

        let mut process = MockProcessApi::new();
        process.expect_name().return_const("gone".to_string());

        let mut world = World::new();
        world.insert_resource(WindowManager(Box::new(wm)));
        let entity = world
            .spawn((BProcess(Box::new(process)), ExistingMarker))
            .id();

        let mut schedule = Schedule::default();
        schedule.add_systems(add_existing_process);
        schedule.run(&mut world);

        assert!(
            world.entity(entity).get::<ExistingMarker>().is_none(),
            "ExistingMarker must be removed even when new_application fails"
        );
    }

    #[test]
    fn slow_frame_reporter_clears_start_and_respects_threshold() {
        use std::time::{Duration, Instant};

        use bevy::app::{App, Update};

        use crate::ecs::systems::{FrameWorkStart, SLOW_FRAME_THRESHOLD, report_slow_frame};

        let mut app = App::new();
        app.init_resource::<FrameWorkStart>();
        app.add_systems(Update, report_slow_frame);

        app.world_mut().resource_mut::<FrameWorkStart>().0 = Some(Instant::now());
        app.update();
        assert!(app.world().resource::<FrameWorkStart>().0.is_none());

        let slow_start = Instant::now()
            .checked_sub(SLOW_FRAME_THRESHOLD + Duration::from_millis(25))
            .expect("subtract threshold");
        app.world_mut().resource_mut::<FrameWorkStart>().0 = Some(slow_start);
        app.update();
        assert!(app.world().resource::<FrameWorkStart>().0.is_none());
    }
}
