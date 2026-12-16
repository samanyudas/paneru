//! Deterministic hot-path performance budget tests.
//!
//! Ceilings are deliberately generous so debug/opt-level-1 CI runners stay flake-free
//! while algorithmic (e.g. O(n^2) or accidental blocking) regressions fail loudly.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bevy::ecs::system::SystemState;
use bevy::math::IRect;
use bevy::prelude::*;

use crate::commands::Side;
use crate::ecs::WidthLimits;
use crate::ecs::layout::{FALLBACK_TOP_BAR_HEIGHT, LayoutStrip};
use crate::ecs::state::QueryStateParams;
use crate::ecs::systems::{FrameWorkStart, SLOW_FRAME_THRESHOLD, report_slow_frame};
use crate::manager::window_writer::{FrameWrites, WindowWriters, WriteSink};
use crate::manager::{Origin, Size};

use super::*;

#[test]
fn layout_strip_recompute_20_columns_within_budget() {
    let mut world = World::new();
    let entities: Vec<Entity> = (0..26).map(|_| world.spawn_empty().id()).collect();
    let mut strip = LayoutStrip::new(TEST_WORKSPACE_ID, 0);
    let mut widths: HashMap<Entity, i32> = HashMap::with_capacity(entities.len());

    for (idx, &entity) in entities.iter().enumerate() {
        let width = 360 + i32::try_from((idx % 5) * 90).unwrap();
        widths.insert(entity, width);
        strip.append(entity);
    }
    // Build a realistic mix of stacked and tabbed columns alongside single columns.
    let _ = strip.stack(entities[1], Side::West);
    let _ = strip.stack(entities[4], Side::West);
    let _ = strip.stack(entities[5], Side::West);
    let _ = strip.toggle_tabbed_display(entities[4]);
    let _ = strip.stack(entities[10], Side::West);
    let _ = strip.stack(entities[15], Side::West);
    let _ = strip.stack(entities[20], Side::West);

    let viewport = Size::new(1920, 1080);
    let started = Instant::now();
    let mut total_frames = 0usize;
    for _ in 0..200 {
        let frames = strip.relative_positions_with_minimums(
            viewport,
            &|e| Some(IRect::new(0, 0, widths[&e], 900)),
            &|_| Some(240),
            &|_| None,
            &|_| FALLBACK_TOP_BAR_HEIGHT,
            &|_| WidthLimits::default(),
            &|_| false,
        );
        total_frames += frames.len();
    }
    let elapsed = started.elapsed();

    assert_eq!(total_frames, 200 * entities.len());
    assert!(
        elapsed < Duration::from_millis(500),
        "200 layout recomputes over 26 windows exceeded budget: {elapsed:?}"
    );
}

#[test]
fn query_state_json_encode_20_windows_within_budget() {
    let mut harness = TestHarness::new().with_windows(20);
    harness.settle();

    let world = harness.world();
    let mut system_state: SystemState<QueryStateParams> = SystemState::new(world);

    let started = Instant::now();
    let mut total_bytes = 0usize;
    for _ in 0..50 {
        let params = system_state.get(world).expect("QueryStateParams available");
        let snapshot = params.extract();
        let json = serde_json::to_vec(&snapshot).expect("QueryState encodes to JSON");
        total_bytes += json.len();
    }
    let elapsed = started.elapsed();

    assert!(total_bytes > 0);
    assert!(
        elapsed < Duration::from_millis(750),
        "50 QueryState extractions + JSON encodes over 20 windows exceeded budget: {elapsed:?}"
    );
}

struct CountingSink {
    writes: Arc<AtomicUsize>,
}

impl WriteSink for CountingSink {
    type Window = i32;

    fn begin(&mut self) {}

    fn set_position(&mut self, _window: &Self::Window, _origin: Origin) {
        self.writes.fetch_add(1, Ordering::Relaxed);
    }

    fn set_size(&mut self, _window: &Self::Window, _size: Size) {
        self.writes.fetch_add(1, Ordering::Relaxed);
    }

    fn read_frame(&mut self, _window: &Self::Window) -> Option<IRect> {
        None
    }

    fn raise(&mut self, _window: &Self::Window) {}

    fn finish(&mut self) {}
}

#[test]
fn window_writer_batch_flush_within_budget() {
    let write_count = Arc::new(AtomicUsize::new(0));
    let sink_count = Arc::clone(&write_count);
    let writers = Arc::new(WindowWriters::new(
        Duration::from_secs(5),
        Duration::from_millis(5),
        move |_| CountingSink {
            writes: Arc::clone(&sink_count),
        },
    ));

    let started = Instant::now();
    let mut handles: Vec<FrameWrites<CountingSink>> = (0..25)
        .map(|i| {
            FrameWrites::new(Arc::clone(&writers)).starting_at(IRect::new(
                i * 10,
                20,
                i * 10 + 400,
                620,
            ))
        })
        .collect();

    for (idx, handle) in handles.iter_mut().enumerate() {
        let pid = 100 + i32::try_from(idx % 5).unwrap();
        let win_id = i32::try_from(idx).unwrap();
        let x = (win_id + 1) * 50;
        handle.place(Some(pid), || win_id, IRect::new(x, 20, x + 520, 740));
    }

    assert!(
        writers.flush(Duration::from_secs(2)),
        "window writer flush timed out"
    );
    let elapsed = started.elapsed();

    assert!(
        write_count.load(Ordering::Relaxed) >= 50,
        "expected both position and size writes across 25 windows"
    );
    assert!(
        elapsed < Duration::from_millis(750),
        "batching and flushing 25 window writes across 5 apps exceeded budget: {elapsed:?}"
    );
}

#[test]
fn slow_frame_reporter_clears_start_and_respects_threshold() {
    let mut app = App::new();
    app.init_resource::<FrameWorkStart>();
    app.add_systems(Update, report_slow_frame);

    // Fast frame clears FrameWorkStart cleanly.
    app.world_mut().resource_mut::<FrameWorkStart>().0 = Some(Instant::now());
    app.update();
    assert!(app.world().resource::<FrameWorkStart>().0.is_none());

    // Simulated slow frame (> SLOW_FRAME_THRESHOLD) also clears FrameWorkStart cleanly.
    let slow_start = Instant::now()
        .checked_sub(SLOW_FRAME_THRESHOLD + Duration::from_millis(25))
        .expect("subtract threshold");
    app.world_mut().resource_mut::<FrameWorkStart>().0 = Some(slow_start);
    app.update();
    assert!(app.world().resource::<FrameWorkStart>().0.is_none());
}
